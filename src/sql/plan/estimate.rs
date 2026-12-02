//! An estimate of any query (`docs/sql-estimate-plan.md`, section 5): the rows a plan is
//! expected to give and what one run of it is expected to cost, in rows walked, kept in
//! the plan as a note on it, not as part of what it reads.
//!
//! - **An [`Estimate`]** is in `Node::Query` and `Node::Join` as a [`Note`], boxed, and in
//!   `Union` (itself boxed), their last field, and equal to any other, so that two plans
//!   that read alike are equal whatever their numbers. A block that is not estimated holds
//!   [`Note::NONE`] or [`Estimate::NONE`], which nothing reads and `EXPLAIN ESTIMATE` never
//!   meets. Boxed, a note grows a node by a word: the 40 bytes of the numbers inline in
//!   `Node::Query`, held by each subquery's plan, overflowed `depth`'s alias of a chain of
//!   `ALL` on 448 KiB in the derived `Clone` (section 10).
//! - **The rows of a block**, in the order it is run: its read's or its join's rows; a
//!   grouping no more than before it, and no more than the product of its keys' values
//!   where each is a bare column (none: 1); a half for each conjunct of a `HAVING`; a
//!   `SELECT DISTINCT` as a grouping by its items; a `LIMIT` no more than its count after
//!   its offset ([`tail`]).
//! - **The cost of a block** is its reads' and what its conjuncts cost to evaluate, cut
//!   where it stops early ([`cut`], [`under_exists`]), and, where it runs once a statement,
//!   its uncorrelated subqueries' and its subqueries in `FROM`'s runs, once each and never
//!   cut ([`Estimate::once`]). A sort, a grouping and the outputs are not costed: every
//!   plan of a block makes the same ones.
//! - **A compound**: its arms' rows and costs summed, then its `LIMIT`, and what its sort
//!   keys' subqueries cost ([`compound`]).
//! - **Every number is [`sound`]** where it is made: no more than [`MOST`], and a NaN or a
//!   number below 0 refused in a debug build, since a NaN is what marks a block not
//!   estimated (found by the verification of the review's fixes).
//!
//! Every function here is a loop over lists of its own, and none recurses over an
//! expression (section 10).

use std::fmt;

use super::block;
use super::choose::read_cost;
use super::index::{Form, Template};
use super::{Group, Key, Node, Output, Source, Tuning, Window};
use crate::sql::expr::{Bound, Capture, Held, Subquery};

/// How many values a set is weighed as having where its subquery is not estimated: the
/// reference alone, whose blocks are never estimated (section 3), and whose plan orders
/// its loops by the estimate all the same. Elsewhere a set is sized by its subquery's
/// estimate (section 6), and `SET_VALUES`, which stood for every set, is gone.
const UNESTIMATED_SET: f64 = 10.0;

/// The greatest number an estimate holds: a quintillion rows, or rows walked, past which
/// one plan is as bad as another. Each number is held to it where it is made ([`sound`]),
/// and the loops' search holds its rows and costs to it, so that none is infinite (found by
/// the verification of the review's fixes: a join of 110 tables of 1,000 rows gave more
/// than an `f64` holds, and `EXPLAIN ESTIMATE` an infinity).
pub(in crate::sql) const MOST: f64 = 1e18;

/// `x`, a number an estimate holds, as it is kept: no more than [`MOST`]. A NaN, or a number
/// below 0, is a fault of the estimate, refused in a debug build, where it is made: a NaN
/// is also what marks a block not estimated, so that a NaN kept would drop its `estimate:`
/// line unseen (the verification of the review's fixes). A release build keeps [`MOST`] for
/// a NaN.
pub(in crate::sql) fn sound(x: f64) -> f64 {
    debug_assert!(x >= 0.0, "an estimate's number: {x}");
    x.min(MOST)
}

/// What a plan is expected to give and to cost: a note on the plan, not part of what it
/// reads. Equal to any other, so that two plans that read alike are equal; its `Debug`
/// form `NONE` where it is [`Estimate::NONE`].
#[derive(Clone, Copy)]
pub(in crate::sql) struct Estimate {
    /// The rows one run gives.
    pub(in crate::sql) rows: f64,
    /// What one run costs, in rows walked.
    pub(in crate::sql) cost: f64,
    /// How many values its first result column is expected to hold, the size of a set of
    /// it (section 6): its rows, and no more than the column's values where it is a bare
    /// column of the block's row.
    pub(in crate::sql) values: f64,
    /// Of `cost`, what is paid once a statement however few of its rows are wanted: the
    /// runs of its uncorrelated subqueries and of its subqueries in `FROM`, made whole
    /// before its first row, which a cut leaves whole ([`Estimate::pay_once`]).
    pub(in crate::sql) once: f64,
    /// Of `cost`, what a run pays however few of its rows are wanted, beside `once`: a
    /// join's held tables' reads, each paid before the first joined row
    /// (`docs/sql-ordered-reads-plan.md`, section 5), which every cut leaves whole.
    pub(in crate::sql) whole: f64,
}

impl Estimate {
    /// The estimate of a block that is not estimated: NaNs, which nothing reads.
    pub(in crate::sql) const NONE: Estimate = Estimate {
        rows: f64::NAN,
        cost: f64::NAN,
        values: f64::NAN,
        once: f64::NAN,
        whole: f64::NAN,
    };

    /// Whether this is [`Estimate::NONE`].
    pub(in crate::sql) fn is_none(&self) -> bool {
        self.rows.is_nan()
    }

    /// This estimate, made, as it is kept: each number [`sound`].
    pub(in crate::sql) fn sound(self) -> Estimate {
        Estimate {
            rows: sound(self.rows),
            cost: sound(self.cost),
            values: sound(self.values),
            once: sound(self.once),
            whole: sound(self.whole),
        }
    }

    /// `cost` added, paid once a statement: [`Estimate::once`].
    pub(in crate::sql) fn pay_once(&mut self, cost: f64) {
        self.cost += cost;
        self.once += cost;
    }
}

impl PartialEq for Estimate {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl fmt::Debug for Estimate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_none() {
            return f.write_str("NONE");
        }
        let mut s = f.debug_struct("Estimate");
        s.field("rows", &self.rows)
            .field("cost", &self.cost)
            .field("values", &self.values)
            .field("once", &self.once);
        // Left out where nothing is paid whole, so that a plan's form is as it was before
        // the ordered-reads plan.
        if self.whole != 0.0 {
            s.field("whole", &self.whole);
        }
        s.finish()
    }
}

/// An estimate as a node of one source or of a join holds it: the rows its read gathers
/// (a node of one source's; [`Gathered::NONE`] for a join's) and its [`Estimate`], boxed,
/// so that the node grows by a word; `None` where its block is not estimated. Equal to any
/// other; its `Debug` form `NONE` where it is [`Note::NONE`].
#[derive(Clone)]
pub(in crate::sql) struct Note(Option<Box<(Gathered, Estimate)>>);

impl Note {
    pub(in crate::sql) const NONE: Note = Note(None);

    /// The note of `estimate`, made, a read of one source gathering `gathered`: each
    /// number [`sound`], so that a NaN made there is refused, not taken for a block not
    /// estimated. A block not estimated holds [`Note::NONE`].
    pub(in crate::sql) fn of(gathered: Gathered, estimate: Estimate) -> Note {
        let gathered = Gathered {
            rows: sound(gathered.rows),
            ..gathered
        };
        Note(Some(Box::new((gathered, estimate.sound()))))
    }

    /// The note of `estimate`, made, a join's: [`Gathered::NONE`] beside it.
    pub(in crate::sql) fn joined(estimate: Estimate) -> Note {
        Note(Some(Box::new((Gathered::NONE, estimate.sound()))))
    }

    pub(in crate::sql) fn estimate(&self) -> Estimate {
        self.0.as_ref().map_or(Estimate::NONE, |b| b.1)
    }

    pub(in crate::sql) fn gathered(&self) -> Gathered {
        self.0.as_ref().map_or(Gathered::NONE, |b| b.0)
    }

    /// Its estimate, to change; `None` where it is [`Note::NONE`].
    pub(in crate::sql) fn estimate_mut(&mut self) -> Option<&mut Estimate> {
        self.0.as_mut().map(|b| &mut b.1)
    }
}

impl PartialEq for Note {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl fmt::Debug for Note {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            None => f.write_str("NONE"),
            Some(b) => (f.debug_tuple("Note")).field(&b.0).field(&b.1).finish(),
        }
    }
}

/// Where a read's number of rows came from (section 8): a share or a length taken, one row
/// a range of a unique index with a point on every column, a count of its ranges
/// (`docs/sql-counts-plan.md`, section 5), or the table's statistics
/// (`docs/sql-statistics-plan.md`, section 8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::sql) enum Word {
    Guessed,
    Unique,
    Counted,
    /// From the table's statistics (`docs/sql-statistics-plan.md`, section 8).
    Statistics,
}

impl Word {
    pub(in crate::sql) fn text(self) -> &'static str {
        match self {
            Word::Guessed => "guessed",
            Word::Unique => "unique",
            Word::Counted => "counted",
            Word::Statistics => "statistics",
        }
    }
}

/// The rows a read of one source gathers, and where the number came from: beside a
/// `Node::Query`'s estimate, an `UPDATE`'s and a `DELETE`'s. Equal to any other; its `Debug`
/// form `NONE` where it is [`Gathered::NONE`].
#[derive(Clone, Copy)]
pub(in crate::sql) struct Gathered {
    pub(in crate::sql) rows: f64,
    pub(in crate::sql) word: Word,
}

impl Gathered {
    pub(in crate::sql) const NONE: Gathered = Gathered {
        rows: f64::NAN,
        word: Word::Guessed,
    };
}

impl PartialEq for Gathered {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl fmt::Debug for Gathered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.rows.is_nan() {
            return f.write_str("NONE");
        }
        (f.debug_struct("Gathered"))
            .field("rows", &self.rows)
            .field("word", &self.word)
            .finish()
    }
}

/// What a step of a join is expected to read (section 5): the outer rows that reach it,
/// the rows its read gathers (once for a held table, for each outer row for a lookup or a
/// table read again), where that number came from, the rows it gives for each outer row,
/// and what it costs in all. Equal to any other; its `Debug` form `NONE` where it is
/// [`Stepped::NONE`].
#[derive(Clone, Copy)]
pub(in crate::sql) struct Stepped {
    pub(in crate::sql) outer: f64,
    pub(in crate::sql) read: f64,
    pub(in crate::sql) word: Word,
    pub(in crate::sql) kept: f64,
    pub(in crate::sql) cost: f64,
    /// Read for each outer row: looked up, or held past the budget and read again.
    pub(in crate::sql) each: bool,
    /// Held and keyed (`docs/sql-new-reads-plan.md`, section 4).
    pub(in crate::sql) keyed: bool,
    /// Looked up and kept by its values: the values it is expected to look up (section 6).
    pub(in crate::sql) values: Option<f64>,
}

impl Stepped {
    pub(in crate::sql) const NONE: Stepped = Stepped {
        outer: f64::NAN,
        read: f64::NAN,
        word: Word::Guessed,
        kept: f64::NAN,
        cost: f64::NAN,
        each: false,
        keyed: false,
        values: None,
    };

    pub(in crate::sql) fn is_none(&self) -> bool {
        self.cost.is_nan()
    }

    /// This step's numbers, made, as they are kept: each [`sound`].
    pub(in crate::sql) fn sound(self) -> Stepped {
        Stepped {
            outer: sound(self.outer),
            read: sound(self.read),
            kept: sound(self.kept),
            cost: sound(self.cost),
            values: self.values.map(sound),
            ..self
        }
    }
}

impl PartialEq for Stepped {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl fmt::Debug for Stepped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_none() {
            return f.write_str("NONE");
        }
        let mut s = f.debug_struct("Stepped");
        s.field("outer", &self.outer)
            .field("read", &self.read)
            .field("word", &self.word)
            .field("kept", &self.kept)
            .field("cost", &self.cost)
            .field("each", &self.each);
        // Left out where it is not, so that a step's form is as it was.
        if self.keyed {
            s.field("keyed", &self.keyed);
        }
        if let Some(values) = self.values {
            s.field("values", &values);
        }
        s.finish()
    }
}

/// A read of one source as the estimate has it (sections 4 and 5): the rows it gathers and
/// where the number came from, the rows its filter keeps, and what it costs.
#[derive(Debug, Clone, Copy)]
pub(in crate::sql) struct Read {
    pub(in crate::sql) gathered: Gathered,
    pub(in crate::sql) kept: f64,
    pub(in crate::sql) cost: f64,
}

impl Read {
    pub(in crate::sql) const NONE: Read = Read {
        gathered: Gathered::NONE,
        kept: f64::NAN,
        cost: f64::NAN,
    };

    pub(in crate::sql) fn is_none(&self) -> bool {
        self.cost.is_nan()
    }

    /// The read of one source, made, as it is kept: each number [`sound`].
    pub(in crate::sql) fn sound(gathered: Gathered, kept: f64, cost: f64) -> Read {
        Read {
            gathered: Gathered {
                rows: sound(gathered.rows),
                ..gathered
            },
            kept: sound(kept),
            cost: sound(cost),
        }
    }

    /// This read, a scan, once `order::access` has put an index read whole for the order
    /// in its place: what the index's read costs in place of the scan's, and what its
    /// filter costs kept (found by the review of the build).
    pub(in crate::sql) fn through_whole_index(&mut self, tuning: Tuning) {
        let length = self.gathered.rows;
        let search = super::choose::search(tuning, None, length);
        let whole = read_cost(tuning, length, Some(1.0), length, search);
        let index = whole - read_cost(tuning, length, None, length, 0.0);
        self.cost = sound(self.cost + index);
    }
}

impl PartialEq for Read {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// The product of the shares of the conjuncts at `list`, places in the list `shares` and
/// `families` are of, each in the order of their places, by the conditions plan's rule of a
/// family (section 9): a conjunct weighs 1 where one of its family comes before it in the
/// list, so that a condition and its copies count once.
pub(in crate::sql) fn weighed(shares: &[f64], families: &[Option<usize>], list: &[usize]) -> f64 {
    let mut list = list.to_vec();
    list.sort_unstable();
    let mut product = 1.0;
    for (k, &i) in list.iter().enumerate() {
        let counted =
            families[i].is_some_and(|f| list[..k].iter().any(|&j| families[j] == Some(f)));
        if !counted {
            product *= shares[i];
        }
    }
    product
}

/// What follows a block's read or its join, as its estimate takes it (section 5): its
/// grouping, `SELECT DISTINCT`, select items, sort keys and window.
#[derive(Clone, Copy)]
pub(in crate::sql) struct Tail<'a> {
    pub(in crate::sql) group: Option<&'a Group>,
    pub(in crate::sql) distinct: bool,
    pub(in crate::sql) output: &'a [Output],
    pub(in crate::sql) order: &'a [Key],
    pub(in crate::sql) window: Option<Window>,
}

/// The rows after each part of a tail (section 5's table), from those the read or the join
/// keeps: the grouping, its `HAVING`, a `SELECT DISTINCT`, and the `LIMIT`.
struct Stages {
    grouped: f64,
    having: f64,
    distinct: f64,
    given: f64,
}

/// The rows after each part of `tail`, from `rows`, those its read or its join keeps: a
/// grouping no more than before it and no more than the product of its keys' values where
/// each is a bare column, one with no key; a half for each conjunct of a `HAVING`; a
/// `SELECT DISTINCT` as a grouping by its items; a `LIMIT` no more than its count after its
/// offset. `values` gives how many values a bare column of the block's row has, and `None`
/// for a position past the source's columns (a group row's aggregate).
fn stages(rows: f64, tail: Tail<'_>, values: &impl Fn(usize) -> Option<f64>) -> Stages {
    // No more than the product of the values of `keys`, where each is a bare column.
    let product = |keys: &mut dyn Iterator<Item = &Bound>| -> Option<f64> {
        let mut product = 1.0;
        for key in keys {
            match key {
                Bound::Column(p) => product *= values(*p)?,
                _ => return None,
            }
        }
        Some(product)
    };
    let mut grouped = rows;
    let mut having = rows;
    if let Some(group) = tail.group {
        if group.keys.is_empty() {
            grouped = 1.0;
        } else if let Some(groups) = product(&mut group.keys.iter().map(|k| &k.value)) {
            grouped = rows.min(groups);
        }
        having = grouped;
        if let Some(conditions) = &group.having {
            let conjuncts = match conditions {
                Bound::Logical {
                    op: sqlparse::ast::LogicalOp::And,
                    operands,
                } => operands.len(),
                _ => 1,
            };
            having *= 0.5f64.powi(conjuncts as i32);
        }
    }
    let mut distinct = having;
    if tail.distinct
        && let Some(groups) = product(&mut tail.output.iter().map(|o| &o.value))
    {
        distinct = having.min(groups);
    }
    Stages {
        grouped,
        having,
        distinct,
        given: limited(distinct, tail.window),
    }
}

/// `rows` cut to `window`: no more than its count, after its offset.
pub(in crate::sql) fn limited(rows: f64, window: Option<Window>) -> f64 {
    match window {
        Some(w) => (rows - w.offset as f64).max(0.0).min(w.count as f64),
        None => rows,
    }
}

/// What a block that stops early costs (section 5): `cost` times the rows it needs over
/// `rows`, those it is estimated to give without stopping, and no more than `cost`.
pub(in crate::sql) fn cut(cost: f64, rows: f64, needed: f64) -> f64 {
    if rows <= needed {
        cost
    } else {
        cost * (needed / rows)
    }
}

/// The estimate of a block: `rows` kept by its read or its join, at `cost`, of which
/// `whole` is paid whatever it reads of its rows (a join's held tables' reads); its tail as
/// [`tail`] has it, and its cost but `whole` [`cut`] where a `LIMIT` with no sort key,
/// grouping or `DISTINCT` stops it early (`docs/sql-ordered-reads-plan.md`, section 5); and
/// what its tail's correlated subqueries cost (section 7): a run for each row that reaches
/// the part that holds one, a key or an aggregate's argument each row grouped, a `HAVING`
/// each group, a sort key each row sorted, a select item each row given (each row a
/// `DISTINCT` compares).
pub(in crate::sql) fn block(
    rows: f64,
    cost: f64,
    whole: f64,
    tail: Tail<'_>,
    values: impl Fn(usize) -> Option<f64>,
) -> Estimate {
    let stages = stages(rows, tail, &values);
    let cost = match tail.window {
        Some(w) if tail.order.is_empty() && tail.group.is_none() && !tail.distinct => {
            whole + cut((cost - whole).max(0.0), rows, w.wanted() as f64)
        }
        _ => cost,
    };
    let correlated = |bounds: &mut dyn Iterator<Item = &Bound>| subquery_costs(bounds, true);
    let mut tail_cost = 0.0;
    if let Some(group) = tail.group {
        let keys = group.keys.iter().map(|k| &k.value);
        let arguments = group.aggregates.iter().filter_map(|a| a.arg.as_ref());
        tail_cost += rows * correlated(&mut keys.chain(arguments));
        tail_cost += stages.grouped * correlated(&mut group.having.iter());
    }
    tail_cost += stages.distinct * correlated(&mut tail.order.iter().map(|k| &k.value));
    let items = if tail.distinct {
        stages.having
    } else {
        stages.given
    };
    tail_cost += items * correlated(&mut tail.output.iter().map(|o| &o.value));
    let first = tail.output.first().and_then(|o| match &o.value {
        Bound::Column(p) => values(*p),
        _ => None,
    });
    Estimate {
        rows: stages.given,
        cost: cost + tail_cost,
        values: first.map_or(stages.given, |v| v.min(stages.given)),
        once: 0.0,
        whole,
    }
}

/// What one run of each subquery in `FROM` among `sources` costs: run once a statement
/// and its rows held, its run is paid once, by the block that reads it where that runs
/// once, or by the block that runs once around the correlated subquery it stands in
/// ([`subquery_costs`]). Before the user's word of 29 November 2026 it was in no cost; a
/// subquery in `FROM` not estimated costs nothing.
pub(in crate::sql) fn derived_costs(sources: &[Source]) -> f64 {
    let mut cost = 0.0;
    for source in sources {
        if let Source::Derived(derived) = source {
            let estimate = of(&derived.node);
            if !estimate.is_none() {
                cost += estimate.cost;
            }
        }
    }
    cost
}

/// What one run of each subquery that `roots` hold costs, each counted once by its number
/// (a row subquery's columns one run): the correlated ones where `correlated`, else the
/// uncorrelated ones (section 7), and with them every uncorrelated one inside a correlated
/// one, at any depth: it runs once a statement, and the correlated one's run, the cost of
/// a block that does not run once, holds none of it (found by the verification of the
/// review's fixes; it was in no cost), and every subquery in `FROM` such a plan reads, run
/// once a statement too ([`derived_costs`]). An uncorrelated one's own cost holds those
/// inside it, its block running once, and a subquery in `FROM`'s cost its own, so the walk
/// enters neither. A walk of the operands with lists of its own (`Bound::parts`, and
/// `block::node_parts` for a correlated subquery's plan); a subquery not estimated costs
/// nothing.
pub(in crate::sql) fn subquery_costs(
    roots: &mut dyn Iterator<Item = &Bound>,
    correlated: bool,
) -> f64 {
    let mut stack: Vec<&Bound> = roots.collect();
    let mut nodes: Vec<&Node> = Vec::new();
    let mut held: Vec<&Subquery> = Vec::new();
    let (mut seen, mut entered): (Vec<usize>, Vec<usize>) = (Vec::new(), Vec::new());
    let mut made: Vec<usize> = Vec::new();
    let mut cost = 0.0;
    loop {
        let subquery = if let Some(subquery) = held.pop() {
            subquery
        } else if let Some(bound) = stack.pop() {
            match bound.parts(&mut stack) {
                Some(Held::Subquery(subquery)) => subquery,
                Some(Held::Row(element)) => &*element.subquery,
                None => continue,
            }
        } else if let Some(node) = nodes.pop() {
            let sources: Vec<&Source> = match node {
                Node::Query { source, .. } => vec![source],
                Node::Join { steps, .. } => steps.iter().map(|s| &s.source).collect(),
                _ => Vec::new(),
            };
            for source in sources {
                if let Source::Derived(derived) = source
                    && !made.contains(&derived.id)
                {
                    made.push(derived.id);
                    cost += derived_costs(std::slice::from_ref(source));
                }
            }
            block::node_parts(node, &mut nodes, &mut stack, &mut held, false);
            continue;
        } else {
            break;
        };
        if subquery.is_correlated() == correlated {
            if !seen.contains(&subquery.id) {
                seen.push(subquery.id);
                let estimate = of(&subquery.node);
                if !estimate.is_none() {
                    cost += estimate.cost;
                }
            }
        } else if !correlated && !entered.contains(&subquery.id) {
            entered.push(subquery.id);
            stack.extend(subquery.captures.iter().filter_map(|c| match c {
                Capture::Alias(value) => Some(value),
                _ => None,
            }));
            nodes.push(&subquery.node);
        }
    }
    cost
}

/// What evaluating `bound` costs for one row (section 7): one run of each correlated
/// subquery it holds. A comparison and every other form cost nothing (assumption 5).
pub(in crate::sql) fn conjunct_cost(bound: &Bound) -> f64 {
    subquery_costs(&mut std::iter::once(bound), true)
}

/// What evaluating the conjuncts at `list` costs on `rows` rows, in turn
/// (section 7): each conjunct's cost for each row that reaches it, those the conjuncts
/// before it in the list keep, since a filter stops at its first conjunct that is not
/// TRUE. `weight` gives what the conjuncts of a prefix of the list keep.
pub(in crate::sql) fn evaluated(
    list: &[usize],
    costs: &[f64],
    rows: f64,
    weight: impl Fn(&[usize]) -> f64,
) -> f64 {
    let mut cost = 0.0;
    for (k, &i) in list.iter().enumerate() {
        if costs[i] > 0.0 {
            cost += costs[i] * rows * weight(&list[..k]);
        }
    }
    cost
}

/// The estimate of a compound of `arms` (section 5): the sum of its arms' rows, a plain
/// `UNION`'s too (an upper bound), then its `LIMIT`; the sum of their costs, cut where a
/// `LIMIT` with no sort key stops it early; and what its sort keys `order` cost (section
/// 7): a run of each correlated subquery for each row sorted, every row of the arms, and,
/// where the compound runs `once`, each uncorrelated one once (found by the verification
/// of the review's fixes: they were in no cost). What its arms pay once, and what they pay
/// whole (`docs/sql-ordered-reads-plan.md`, section 5), is never cut. [`Estimate::NONE`]
/// where an arm has none.
pub(in crate::sql) fn compound(
    arms: &[Node],
    order: &[Key],
    window: Option<Window>,
    once: bool,
) -> Estimate {
    let (mut rows, mut cost, mut values, mut paid) = (0.0, 0.0, 0.0, 0.0);
    let mut whole = 0.0;
    for arm in arms {
        let estimate = of(arm);
        if estimate.is_none() {
            return Estimate::NONE;
        }
        rows += estimate.rows;
        cost += estimate.cost;
        values += estimate.values;
        paid += estimate.once;
        whole += estimate.whole;
    }
    let mut cost = match window {
        Some(w) if order.is_empty() => {
            let kept = paid + whole;
            kept + cut((cost - kept).max(0.0), rows, w.wanted() as f64)
        }
        _ => cost,
    };
    let keys = || order.iter().map(|k| &k.value);
    cost += rows * subquery_costs(&mut keys(), true);
    let rows = limited(rows, window);
    let mut estimate = Estimate {
        rows,
        cost,
        values: values.min(rows),
        once: paid,
        whole,
    };
    if once {
        estimate.pay_once(subquery_costs(&mut keys(), false));
    }
    estimate.sound()
}

/// How many values the set of `subquery` is weighed as holding (section 6): the values of
/// its first column, as its estimate has them; [`UNESTIMATED_SET`] where it is not
/// estimated.
pub(in crate::sql) fn set_size(subquery: &Subquery) -> f64 {
    let estimate = of(&subquery.node);
    if estimate.is_none() || sets_of_ten() {
        UNESTIMATED_SET
    } else {
        estimate.values
    }
}

/// How many rows the row set of `subquery` is weighed as holding (section 6): its
/// estimated rows; [`UNESTIMATED_SET`] where it is not estimated.
pub(in crate::sql) fn row_set_size(subquery: &Subquery) -> f64 {
    let estimate = of(&subquery.node);
    if estimate.is_none() || sets_of_ten() {
        UNESTIMATED_SET
    } else {
        estimate.rows
    }
}

#[cfg(test)]
thread_local! {
    /// For the counts plan's measurement (`docs/sql-counts-plan.md`, section 9, part two):
    /// every set weighed as [`UNESTIMATED_SET`] values on this thread, the rule before the
    /// estimate plan, so that the two can be timed side by side.
    pub(in crate::sql) static SETS_OF_TEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether every set is weighed as [`UNESTIMATED_SET`] values: for the measurement alone.
fn sets_of_ten() -> bool {
    #[cfg(test)]
    return SETS_OF_TEN.with(std::cell::Cell::get);
    #[cfg(not(test))]
    false
}

/// The size of the set a made read's `templates` read, if one does: of a set, its values;
/// of a row set, its rows.
pub(in crate::sql) fn set_of(templates: &[Template]) -> Option<(usize, f64)> {
    templates.iter().find_map(|t| match &t.form {
        Form::Set { subquery, .. } => Some((t.column, set_size(subquery))),
        Form::RowSet { subquery, .. } => Some((t.column, row_set_size(subquery))),
        _ => None,
    })
}

/// The estimate a query's plan holds: [`Estimate::NONE`] for any other node.
pub(in crate::sql) fn of(node: &Node) -> Estimate {
    match node {
        Node::Query { estimate, .. } | Node::Join { estimate, .. } => estimate.estimate(),
        Node::Union(union) => union.estimate,
        _ => Estimate::NONE,
    }
}

/// `node`, the plan of a subquery under `EXISTS`, before `block::existing` leaves out what
/// it never evaluates (section 5): where it gives its rows as it reads them (no grouping and
/// no `DISTINCT`; for a compound, its arms in turn), its cost without its select items' and
/// sort keys' correlated subqueries, which `existing` drops (a compound's sort keys, every
/// one: its estimate made again with none), and then cut to the share of its rows it needs,
/// one, what it pays once and what it pays whole (a join's held tables' reads:
/// `docs/sql-ordered-reads-plan.md`, section 5) left whole. Its rows stand. A compound's arms
/// keep what their items cost.
pub(in crate::sql) fn under_exists(node: &mut Node) {
    let (estimate, dropped) = match node {
        Node::Query {
            estimate,
            output,
            order,
            window,
            group: None,
            distinct: None,
            ..
        }
        | Node::Join {
            estimate,
            output,
            order,
            window,
            group: None,
            distinct: None,
            ..
        } => {
            // A sort key is costed on the rows sorted, which are the rows given where no
            // window cuts them; under a window, its sort keys are kept by the proofs.
            let keys = order.iter().map(|k| &k.value).filter(|_| window.is_none());
            let mut roots = output.iter().map(|o| &o.value).chain(keys);
            (estimate.estimate_mut(), subquery_costs(&mut roots, true))
        }
        Node::Union(union) => {
            if !union.estimate.is_none() {
                union.estimate = compound(&union.arms, &[], union.window, false);
            }
            (Some(&mut union.estimate), 0.0)
        }
        _ => return,
    };
    if let Some(estimate) = estimate
        && !estimate.is_none()
    {
        let kept = estimate.once + estimate.whole;
        let cost = (estimate.cost - kept - estimate.rows * dropped).max(0.0);
        estimate.cost = sound(kept + cut(cost, estimate.rows, 1.0));
    }
}
