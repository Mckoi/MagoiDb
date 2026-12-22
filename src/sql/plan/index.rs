//! Index picking (`docs/index-picking-plan.md`): the conjuncts of a query's `WHERE` that
//! an index of the table answers become ranges of `tables::Tx::index_range`.
//!
//! - **A usable conjunct** (section 3) compares one column of the table with a
//!   constant that is not NULL, in the order the column's index keeps: `=`, `<`, `<=`,
//!   `>`, `>=` (a constant on either side), `BETWEEN`, `IN`, `IS NULL`, `IS NOT NULL`;
//!   or is a `LIKE` of a column whose pattern was read when the plan was made and has a
//!   stem, in the column's own collation, which has an end function
//!   (`docs/sql-functions-plan.md`, section 10); or is a BOOLEAN column bare, under `NOT`,
//!   or under `IS [NOT] TRUE` or `FALSE`, which gives points (`docs/sql-conditions-plan.md`,
//!   section 7). Recognising one is one `match` on the conjunct and its operands' nodes:
//!   nothing recurses.
//! - **A `LIKE` stays in the filter.** Its stem's range holds every row the pattern
//!   matches and may hold others, so it gives bounds and is not answered; every other
//!   usable conjunct the walk takes leaves the filter.
//! - **A constant's cut** (section 5) is its place in the order of the column's type,
//!   so that an INTEGER column compared with a REAL, and the reverse, gives bounds as a
//!   constant of the column's own type does.
//! - **An index's walk** (section 4) takes points on its first columns, then at most
//!   one range on the next; each combination of points is one range, and the ranges
//!   never overlap and are in the index's order. A column's points are met
//!   (`docs/sql-conditions-plan.md`, section 6): the values every conjunct of points on it
//!   has, cut by its bounds that leave the filter, so that `c = 1 AND c = 2` reads nothing.
//! - **The pick** (section 6): of the indexes the handle can open whose walk took
//!   something, the best by a rule that reads the table's handle alone; the conjuncts
//!   its ranges answer leave the filter, and the rest stay in the order written.
//! - **A row bound** (`docs/sql-row-values-plan.md`, section 7): a row of the table's
//!   columns compared with constants by `<`, `<=`, `>` or `>=` is one bound of several
//!   columns, from or to a key of the row's first column and as many of the index's next
//!   columns as are the row's next, in order. A lower one leaves the filter where its key
//!   was cut by nothing but a NULL or a constant between two values; an upper one stays.
//! - **Row points** (the same section): a row of the table's columns `IN` a list of rows
//!   of constants gives points of several columns, one range for each row, on the run of
//!   the index's columns that are the row's, and leaves the filter where that run is the
//!   whole row; `IN` of an uncorrelated subquery of several columns is a row set, a made
//!   read's template, as an `IN`'s set is.
//! - **A made read** (`docs/sql-subqueries-plan.md`, section 8): a value known only when
//!   the read opens, a captured value, an uncorrelated scalar subquery's or an
//!   uncorrelated `IN`'s set, is a template's, and the ranges are made when the read
//!   opens. A set gives points that are read only where they cost less than a scan, and
//!   stays in the filter.

use std::cmp::{Ordering, Reverse};
use std::ops::Bound as Edge;

use sqlparse::ast::LogicalOp;

use super::choose::{self, SEARCH};
use super::estimate::Read;
use super::{Access, Ids, Range};
use crate::model::tables::{Collations, Column, DEFAULT_COLLATION, Index, Table, Type, Value};
use crate::sql::Error;
use crate::sql::exec::note::{self, Rule};
use crate::sql::expr::eval::{Env, integer_against_real};
use crate::sql::expr::like::{Pattern, stem};
use crate::sql::expr::{Bound, By, CompareOp, RowForm, Subquery};

/// What [`pick_at`] chose: how the rows are read, the filter left for them, and, for an
/// index, the positions among its columns that every range holds to one point
/// (`docs/sql-order-limit-plan.md`, section 8), in the index's order.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) struct Picked {
    pub(in crate::sql) access: Access,
    pub(in crate::sql) filter: Option<Bound>,
    pub(in crate::sql) fixed: Vec<usize>,
    /// What the estimate reads of the pick.
    pub(in crate::sql) reach: Reach,
    /// The read as the estimate has it, where its block is estimated
    /// ([`conditions::picked`](super::conditions::picked)); [`Read::NONE`] otherwise.
    pub(in crate::sql) read: Read,
    /// How an index that holds a tail's keys is read (`docs/sql-heuristics-plan.md`,
    /// section 6): [`Order::Held`] in its order wherever it holds them, as before the plan;
    /// [`Order::Sorted`] where the weighing picked it sorted; [`Order::Then`] in its order
    /// with the budget and the fallback the weighing gave.
    pub(in crate::sql) order: Order,
}

/// How a pick's index is read under a tail's keys and window (`docs/sql-heuristics-plan.md`,
/// section 6), which [`order::access`](super::order::access) reads.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) enum Order {
    /// In its order where it holds the keys: no weighing ran.
    Held,
    /// Sorted, though it holds the keys: the weighing took it so.
    Sorted,
    /// In its order where it holds the keys, giving up and falling back as this says.
    Then(Box<super::Then>),
    /// A made read in its index's order where it holds the keys, giving up after these
    /// rows by id onto its own ranges sorted (`docs/sql-ordered-reads-plan.md`, section 9).
    Budget(u64),
}

/// What the estimate reads of a pick (`docs/sql-estimate-plan.md`, section 4): the places
/// among the conjuncts given of those its ranges answer, how many ranges it reads (a set's
/// not counted), whether each holds one row at most (a unique index with a point on every
/// column), and the table's column a made read's set is of with the values it is
/// estimated to hold (`docs/sql-estimate-plan.md`, section 6).
#[derive(Debug, Clone, Default, PartialEq)]
pub(in crate::sql) struct Reach {
    pub(in crate::sql) answered: Vec<usize>,
    pub(in crate::sql) ranges: usize,
    /// The columns of the key its searches compare (`docs/sql-heuristics-plan.md`,
    /// section 5): the most of any of its ranges' bounded ends.
    pub(in crate::sql) columns: usize,
    pub(in crate::sql) unique: bool,
    pub(in crate::sql) set: Option<(usize, f64)>,
    /// What its ranges hold to points, where statistics can give its rows
    /// (`docs/sql-statistics-plan.md`, section 8).
    pub(in crate::sql) pointed: Option<Pointed>,
}

/// What a read's ranges hold to points (`docs/sql-statistics-plan.md`, section 8): its
/// index, how many of the index's first columns have points, and the places among the
/// conjuncts given of those that give them, which the rows a value of those columns, as
/// analysed, stand for. None is made for row points or a set, which the shares weigh.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) struct Pointed {
    pub(in crate::sql) index: String,
    pub(in crate::sql) columns: usize,
    pub(in crate::sql) answered: Vec<usize>,
}

impl Picked {
    /// A scan, with `filter` its filter.
    pub(in crate::sql) fn scan(filter: Option<Bound>) -> Self {
        Picked {
            access: Access::Scan,
            filter,
            fixed: Vec::new(),
            reach: Reach::default(),
            read: Read::NONE,
            order: Order::Held,
        }
    }
}

/// How a query on `table`, whose columns start at `start` in the row the conjuncts read,
/// reads its rows, and the filter left for them (section 6): the best index by the rule,
/// with the conjuncts its ranges answer taken out; or, if no index the handle can open
/// takes anything, the scan with every conjunct written. A table of a join
/// (`docs/sql-joins-plan.md`, section 7) has its conjuncts over the joined row, each
/// reading this table alone. The first `written` of `conjuncts` stay in the filter where
/// the read does not answer them: the conjuncts written, and for a table of a join the
/// inferred ones it evaluates (`docs/sql-conditions-plan.md`, "After the review"); the
/// rest, inferred (section 8), are taken by a read and never left in the filter. It
/// reads the table's handle and the handle's collations, nothing else.
///
/// The index is the candidate `take` names (`docs/sql-counts-plan.md`, section 6), the
/// pick by cost a gather made, its walk made again over these conjuncts; else, or where
/// no candidate is of that name, the first, the rule's. A made read is picked by the rule
/// whatever `take` says.
pub(in crate::sql) fn pick_at(
    table: &Table,
    start: usize,
    collations: &Collations,
    conjuncts: Vec<Bound>,
    written: usize,
    take: Option<&str>,
) -> Picked {
    if let Some(made) = made_pick(table, start, collations, &conjuncts, written) {
        return made;
    }
    let refs: Vec<&Bound> = conjuncts.iter().collect();
    let mut candidates = walks(table, start, collations, &refs);
    if candidates.is_empty() {
        let mut conjuncts = conjuncts;
        conjuncts.truncate(written);
        return Picked::scan(super::join::and(conjuncts));
    }
    let at = take
        .and_then(|name| candidates.iter().position(|c| c.index == name))
        .unwrap_or(0);
    let Candidate {
        index,
        walk,
        ranges,
        unique,
        pointed,
    } = candidates.swap_remove(at);
    let fixed = (walk.points.iter().enumerate())
        .filter(|(_, points)| points.len() == 1)
        .map(|(i, _)| i)
        .collect();
    let residual: Vec<Bound> = (conjuncts.into_iter().enumerate())
        .take(written)
        .filter(|(i, _)| !walk.answered.contains(i))
        .map(|(_, conjunct)| conjunct)
        .collect();
    let filter = super::join::and(residual);
    // What a tail needs of the ids is settled after the pick, by `plan/order.rs`.
    let ids = Ids::Any;
    let reach = Reach {
        answered: walk.answered.clone(),
        ranges: ranges.len(),
        columns: key_columns(&ranges),
        unique,
        set: None,
        pointed,
    };
    Picked {
        access: Access::index(index, ranges, ids),
        filter,
        fixed,
        reach,
        read: Read::NONE,
        order: Order::Held,
    }
}

/// The pick of a made read (`docs/sql-subqueries-plan.md`, section 8), if the best index
/// over the conjuncts takes a value known only when the read opens: the index by the rank
/// of [`look_up`] over the conjuncts' templates, a set counted as a range of both bounds;
/// its conjuncts that leave the filter taken out, a set's kept, and the conjuncts after
/// the first `written`, inferred ones that only a read takes, never kept. `None` where
/// no conjunct waits for the read, or the best index takes none that does: the pick of
/// today, by constants alone.
fn made_pick(
    table: &Table,
    start: usize,
    collations: &Collations,
    conjuncts: &[Bound],
    written: usize,
) -> Option<Picked> {
    let refs: Vec<&Bound> = conjuncts.iter().collect();
    let looked = made_looked(table, start, collations, &refs)?;
    let residual: Vec<Bound> = (conjuncts.iter().enumerate())
        .take(written)
        .filter(|(i, _)| !looked.answered.contains(i))
        .map(|(_, conjunct)| conjunct.clone())
        .collect();
    let set = super::estimate::set_of(&looked.templates);
    let reach = Reach {
        answered: looked.answered.clone(),
        ranges: looked.ranges,
        columns: looked.columns,
        unique: looked.unique,
        set,
        pointed: looked.pointed.clone(),
    };
    Some(Picked {
        access: Access::Made {
            index: looked.index,
            values: looked.templates,
            ids: Ids::Any,
            budget: None,
            carry: false,
        },
        filter: super::join::and(residual),
        fixed: Vec::new(),
        reach,
        read: Read::NONE,
        order: Order::Held,
    })
}

/// The positions among `index`'s columns, of a table of `columns`, that every range a made
/// read's `templates` make holds to one value when the read opens
/// (`docs/sql-ordered-reads-plan.md`, section 9): from the first, each column an `=` of a
/// constant, a captured value, an outer column or an uncorrelated scalar subquery gives a
/// point on, as the walk takes a column's points before the next; the first column with
/// none ends them.
pub(in crate::sql) fn made_fixed(
    index: &Index,
    columns: &[Column],
    templates: &[Template],
) -> Vec<usize> {
    let mut fixed = Vec::new();
    for (j, c) in positions(index, columns).into_iter().enumerate() {
        let Some(c) = c else {
            break;
        };
        let one = (templates.iter()).any(|t| {
            t.column == c
                && match &t.form {
                    Form::Value { op, .. } | Form::Compare { op, .. } => *op == CompareOp::Eq,
                    Form::Gives(Gives::Points(points)) => points.len() == 1,
                    Form::In(list) => list.len() == 1,
                    _ => false,
                }
        });
        if !one {
            break;
        }
        fixed.push(j);
    }
    fixed
}

/// Whether a read whose ranges `templates` make, a lookup's or a made read's, is never read
/// as a scan when it opens (`docs/sql-ordered-reads-plan.md`, section 7, "Never a scan"): its
/// walk takes a template that never drops out of it, a point or a bound that is no `ALL`'s.
/// A set and a row set whose points cost more than a scan, and an `ALL` over no rows, drop
/// out, each the last thing its walk takes; one that does strands nothing else.
pub(in crate::sql) fn never_scans(templates: &[Template]) -> bool {
    (templates.iter()).any(|t| {
        !t.may_drop()
            && !matches!(
                t.form,
                Form::Set { .. } | Form::RowSet { .. } | Form::Quantified { all: true, .. }
            )
    })
}

/// The index of a made read over `conjuncts`, as [`made_pick`] has it: `None` where no
/// conjunct waits for the read, or the best index takes none that does.
pub(in crate::sql) fn made_looked(
    table: &Table,
    start: usize,
    collations: &Collations,
    conjuncts: &[&Bound],
) -> Option<Looked> {
    let columns = table.columns();
    // A value of another source's column has no place in a read of this table alone.
    let templates: Vec<Option<Template>> = (conjuncts.iter())
        .map(|c| template(c, start, columns, collations, None).filter(|t| !t.has_outer()))
        .collect();
    if !templates.iter().flatten().any(Template::waits) {
        return None;
    }
    let looked = best(table, columns, &templates, collations, false, None)?;
    looked
        .templates
        .iter()
        .any(Template::waits)
        .then_some(looked)
}

/// One index of a table and its walk over the conjuncts given: a candidate of the pick
/// (`docs/sql-counts-plan.md`, section 6), with the ranges its walk reads.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) struct Candidate {
    /// The index's stored name.
    pub(in crate::sql) index: String,
    pub(in crate::sql) walk: Walk,
    pub(in crate::sql) ranges: Vec<Range>,
    /// A unique index with a point on every column: each range holds one row at most.
    pub(in crate::sql) unique: bool,
    /// What its ranges hold to points, as [`Reach::pointed`] has it.
    pub(in crate::sql) pointed: Option<Pointed>,
}

impl Candidate {
    /// The positions among its index's columns that every range holds to one point
    /// (`docs/sql-order-limit-plan.md`, section 8), as [`Picked::fixed`] has them.
    pub(in crate::sql) fn fixed(&self) -> Vec<usize> {
        (self.walk.points.iter().enumerate())
            .filter(|(_, points)| points.len() == 1)
            .map(|(i, _)| i)
            .collect()
    }
}

/// The candidates of a read of `table` alone over `conjuncts`, its columns at `start` in
/// the row they read (`docs/sql-counts-plan.md`, section 6): each index the handle can open
/// whose walk takes something, best first by the rule, the first of equal ranks first in
/// the order of `Table::indexes()`, so that the first is [`pick_at`]'s of the rule. None
/// where the read is a made one ([`made_pick`]), whose index the rule picks.
pub(in crate::sql) fn candidates(
    table: &Table,
    start: usize,
    collations: &Collations,
    conjuncts: &[&Bound],
) -> Vec<Candidate> {
    if made_looked(table, start, collations, conjuncts).is_some() {
        return Vec::new();
    }
    walks(table, start, collations, conjuncts)
}

/// For each conjunct `candidate`'s ranges answer, of the `conjuncts` of `table` its walk
/// was made over, the points it holds its column to, the column's points met; `None` for a
/// bound and for row points (`docs/sql-counts-plan.md`, section 8).
pub(in crate::sql) fn answered_points(
    table: &Table,
    start: usize,
    collations: &Collations,
    conjuncts: &[&Bound],
    candidate: &Candidate,
) -> Vec<Option<usize>> {
    let columns = table.columns();
    let at = (table.indexes().find(|ix| ix.name() == candidate.index))
        .map_or_else(Vec::new, |index| positions(index, columns));
    (candidate.walk.answered.iter())
        .map(|&a| {
            let usable = usable_at(conjuncts[a], start, columns, collations)?;
            let Gives::Points(_) = usable.gives else {
                return None;
            };
            let p = at.iter().position(|&c| c == Some(usable.column))?;
            candidate.walk.points.get(p).map(Vec::len)
        })
        .collect()
}

/// What `candidate`'s ranges hold to points (`docs/sql-statistics-plan.md`, section 8):
/// its walk's columns with points and every conjunct it answers on them, those that give
/// the points and each bound that cut them (`met_points`), which the rows a value of those
/// columns stand for; a bound on the next column is weighed after. `None` where it has
/// none, or row points.
fn pointed_of(
    table: &Table,
    start: usize,
    collations: &Collations,
    conjuncts: &[&Bound],
    candidate: &Candidate,
) -> Option<Pointed> {
    let walk = &candidate.walk;
    if walk.points.is_empty() || !walk.joint.is_empty() {
        return None;
    }
    let columns = table.columns();
    let at = (table.indexes().find(|ix| ix.name() == candidate.index))
        .map_or_else(Vec::new, |index| positions(index, columns));
    let answered = (walk.answered.iter().copied())
        .filter(|&a| {
            usable_at(conjuncts[a], start, columns, collations)
                .and_then(|u| at.iter().position(|&c| c == Some(u.column)))
                .is_some_and(|p| p < walk.points.len())
        })
        .collect();
    Some(Pointed {
        index: candidate.index.clone(),
        columns: walk.points.len(),
        answered,
    })
}

/// The walk of each index the handle can open over `conjuncts`, as [`candidates`] gives
/// them, a made read aside.
fn walks(
    table: &Table,
    start: usize,
    collations: &Collations,
    conjuncts: &[&Bound],
) -> Vec<Candidate> {
    let columns = table.columns();
    let usable: Vec<Option<Usable>> = conjuncts
        .iter()
        .map(|c| usable_at(c, start, columns, collations))
        .collect();
    let mut ranked: Vec<(Rank, Candidate)> = Vec::new();
    for index in table.indexes() {
        if !can_open(index, columns, collations) {
            continue;
        }
        let Some(walk) = walk(index, columns, &usable, collations) else {
            continue;
        };
        let rank = Rank::of(index, &walk);
        let mut candidate = Candidate {
            index: index.name().to_string(),
            ranges: ranges(&walk),
            unique: rank.unique_whole,
            walk,
            pointed: None,
        };
        candidate.pointed = pointed_of(table, start, collations, conjuncts, &candidate);
        ranked.push((rank, candidate));
    }
    // Best first; the sort is stable, so the first of equal ranks stays first.
    ranked.sort_by_key(|(rank, _)| Reverse(*rank));
    ranked.into_iter().map(|(_, c)| c).collect()
}

/// The candidates of a read of `table` past an index's first column
/// (`docs/sql-new-reads-plan.md`, section 12) over `conjuncts`, its columns at `start` in the
/// row they read: each index the handle can open, of two columns or more, whose first column no
/// conjunct takes, and of whose later columns the walk takes something, walked as an index of
/// those columns alone; best first by the rule, the first of equal ranks first. Each one's
/// `index` is the index's own name, its ranges those of the columns after the first.
pub(in crate::sql) fn past_first(
    table: &Table,
    start: usize,
    collations: &Collations,
    conjuncts: &[&Bound],
) -> Vec<Candidate> {
    let columns = table.columns();
    let usable: Vec<Option<Usable>> = conjuncts
        .iter()
        .map(|c| usable_at(c, start, columns, collations))
        .collect();
    let mut ranked: Vec<(Rank, Candidate)> = Vec::new();
    for index in table.indexes() {
        let names = index.columns();
        if names.len() < 2 || !can_open(index, columns, collations) {
            continue;
        }
        let Some(first) = columns.iter().position(|c| c.name() == names[0]) else {
            continue;
        };
        // Where a conjunct takes the first column, the index is read as any other.
        let takes_first = usable.iter().flatten().any(|u| match &u.gives {
            Gives::RowPoints(row) => row.columns.contains(&first),
            _ => u.column == first,
        });
        if takes_first {
            continue;
        }
        let rest: Vec<&str> = names[1..].iter().map(String::as_str).collect();
        let past = Index::new(index.name(), &rest);
        let Some(walk) = walk(&past, columns, &usable, collations) else {
            continue;
        };
        let rank = Rank::of(&past, &walk);
        let candidate = Candidate {
            index: index.name().to_string(),
            ranges: ranges(&walk),
            unique: false,
            walk,
            pointed: None,
        };
        ranked.push((rank, candidate));
    }
    ranked.sort_by_key(|(rank, _)| Reverse(*rank));
    ranked.into_iter().map(|(_, c)| c).collect()
}

/// The conjuncts of a bound `WHERE`: the operands of its top `AND`, or the whole of it.
/// The parser merges nested `AND`s into one, and the binder a row `=`'s pairs, but a
/// conjunct can still be an `AND`: an alias of `a AND b` named in an `AND` keeps its
/// value whole, which the executor takes in turn as the filter's own (`exec::keeps`).
/// [`join::and`](super::join::and) of the list is the filter again.
pub(in crate::sql) fn conjuncts(filter: Bound) -> Vec<Bound> {
    match filter {
        Bound::Logical {
            op: LogicalOp::And,
            operands,
        } => operands,
        other => vec![other],
    }
}

/// Whether the handle can open `index`: it has the collation of every TEXT column of
/// it, as `tables` needs to open the index at all.
pub(in crate::sql) fn can_open(index: &Index, columns: &[Column], collations: &Collations) -> bool {
    index.columns().iter().all(|name| {
        columns
            .iter()
            .find(|column| column.name() == name)
            .is_some_and(|column| own_collation(column).is_none_or(|c| collations.contains(c)))
    })
}

/// A candidate's place in the rule (section 6), the better the greater, by the first
/// field that differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Rank {
    /// A unique index with points on every column: each range holds at most one row,
    /// NULL points aside.
    unique_whole: bool,
    /// The columns with points.
    points: usize,
    /// The range on the next column: 2 for both bounds, 1 for one, 0 for none.
    range: u8,
    /// Fewer columns in the index.
    narrow: Reverse<usize>,
}

impl Rank {
    fn of(index: &Index, walk: &Walk) -> Self {
        let width = index.columns().len();
        Self {
            unique_whole: index.is_unique() && walk.points.len() == width,
            points: walk.points.len(),
            range: u8::from(walk.lower.is_some()) + u8::from(walk.upper.is_some()),
            narrow: Reverse(width),
        }
    }
}

/// The most ranges a plan reads (assumption 10): an `IN` whose points would take the
/// number past it is not taken.
pub(in crate::sql) const MAX_RANGES: usize = 64;

/// A constant's place in the order of a column's type (section 5).
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) enum Cut {
    /// Equal to this value of the column's type.
    At(Value),
    /// Above every value below this one, and below it.
    Before(Value),
    /// Above this value, and below every value above it.
    After(Value),
}

impl Cut {
    /// The cut of `k`, not NULL, in the order of a column of type `ty`: `k` itself if
    /// it is of `ty`; for an INTEGER column and a REAL `k`, or a REAL column and an
    /// INTEGER `k`, its place among the column's values in the evaluator's order. `None`
    /// for any other pair.
    pub(in crate::sql) fn of(ty: Type, k: &Value) -> Option<Cut> {
        match (ty, k) {
            (_, k) if k.type_of() == Some(ty) => Some(Cut::At(k.clone())),
            (Type::Integer, Value::Real(r)) => Some(integer_cut(*r)),
            (Type::Real, Value::Integer(i)) => Some(real_cut(*i)),
            _ => None,
        }
    }
}

/// The cut of the REAL `r` among INTEGERs.
fn integer_cut(r: f64) -> Cut {
    // 2^63, exactly: every INTEGER is below it, and at or above its negation.
    const TWO_63: f64 = 9_223_372_036_854_775_808.0;
    let int = Value::Integer;
    if r.is_nan() {
        return if r.is_sign_negative() {
            Cut::Before(int(i64::MIN))
        } else {
            Cut::After(int(i64::MAX))
        };
    }
    if r >= TWO_63 {
        return Cut::After(int(i64::MAX));
    }
    if r < -TWO_63 {
        return Cut::Before(int(i64::MIN));
    }
    // The INTEGER 0 is the positive zero, above the negative one.
    if r == 0.0 && r.is_sign_negative() {
        return Cut::Before(int(0));
    }
    let whole = r.trunc();
    // A whole number in [-2^63, 2^63), so exactly an `i64`.
    let i = whole as i64;
    if whole == r {
        Cut::At(int(i))
    } else if r > 0.0 {
        Cut::After(int(i))
    } else {
        Cut::Before(int(i))
    }
}

/// The cut of the INTEGER `i` among REALs: at the nearest REAL, or just above or just
/// below it. Past 2^53 the nearest REAL is one of `i`'s two neighbours, so no REAL lies
/// between it and `i`.
fn real_cut(i: i64) -> Cut {
    let f = i as f64;
    let real = Value::Real(f);
    match integer_against_real(i, f) {
        Ordering::Equal => Cut::At(real),
        Ordering::Greater => Cut::After(real),
        Ordering::Less => Cut::Before(real),
    }
}

/// One end of a range on a column: a value of the column's type, or NULL for "after
/// NULL", and whether the value itself is inside.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) struct Limit {
    pub(in crate::sql) value: Value,
    pub(in crate::sql) included: bool,
}

impl Limit {
    fn included(value: Value) -> Self {
        Self {
            value,
            included: true,
        }
    }

    fn excluded(value: Value) -> Self {
        Self {
            value,
            included: false,
        }
    }
}

/// What a usable conjunct gives on its column.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) enum Gives {
    /// Values the column must equal one of: none for a conjunct no row meets.
    Points(Vec<Value>),
    Lower(Limit),
    Upper(Limit),
    /// A lower and an upper bound from one conjunct (`BETWEEN`).
    Both(Limit, Limit),
    /// A bound of several columns from a row compared with constants
    /// (`docs/sql-row-values-plan.md`, section 7), on the row's first column and the
    /// columns after it.
    Row(Box<RowBound>),
    /// A row `BETWEEN` of constants: its lower row bound and its upper one, on the row's
    /// first column and the columns after it (the plan's Implementation notes, "After the
    /// build"). It stays in the filter, as its upper bound would.
    RowBetween(Box<[RowBound; 2]>),
    /// Points of several columns from a row `IN` a list of rows of constants (the same
    /// section), on the row's columns.
    RowPoints(Box<RowPoints>),
}

/// Row points: `(c1, ...) IN ((k11, ...), ...)`, not negated, every `c` a column of the
/// table, none twice, and every `k` a constant (`docs/sql-row-values-plan.md`, section 7).
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) struct RowPoints {
    /// The row's columns, among the table's, in the row's order.
    pub(in crate::sql) columns: Vec<usize>,
    /// The list's rows, each a value of each column's type: a row that holds a NULL, or
    /// a constant no value of its column's type is, equals no row and is left out.
    pub(in crate::sql) rows: Vec<Vec<Value>>,
}

/// A row bound: `(c1, ...) op (k1, ...)`, `op` one of `<`, `<=`, `>` and `>=`, every `c` a
/// column of the table and every `k` a constant (`docs/sql-row-values-plan.md`, section
/// 7).
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) struct RowBound {
    /// A lower bound, from `>` or `>=`; else an upper one.
    pub(in crate::sql) lower: bool,
    /// The row's columns after its first, among the table's, in the row's order.
    pub(in crate::sql) rest: Vec<usize>,
    /// The key: the first column's value, then one for each column of `rest` from its
    /// first, as far as the pairs let it go, each a value of its column's type.
    pub(in crate::sql) key: Vec<Value>,
    /// Whether the key's own place is inside the range.
    pub(in crate::sql) included: bool,
}

/// What `column op k` gives, `cut` being `k`'s cut in the column's order: `None` for
/// `<>`.
pub(in crate::sql) fn gives(op: CompareOp, cut: Cut) -> Option<Gives> {
    use Cut::{After, At, Before};
    Some(match (op, cut) {
        (CompareOp::NotEq, _) => return None,
        (CompareOp::Eq, At(v)) => Gives::Points(vec![v]),
        (CompareOp::Eq, Before(_) | After(_)) => Gives::Points(Vec::new()),
        (CompareOp::Lt, At(v) | Before(v)) | (CompareOp::LtEq, Before(v)) => {
            Gives::Upper(Limit::excluded(v))
        }
        (CompareOp::Lt, After(v)) | (CompareOp::LtEq, At(v) | After(v)) => {
            Gives::Upper(Limit::included(v))
        }
        (CompareOp::Gt, At(v) | After(v)) | (CompareOp::GtEq, After(v)) => {
            Gives::Lower(Limit::excluded(v))
        }
        (CompareOp::Gt, Before(v)) | (CompareOp::GtEq, At(v) | Before(v)) => {
            Gives::Lower(Limit::included(v))
        }
    })
}

/// A usable conjunct: the position of its column among the table's columns, what it
/// gives there, and whether it leaves the filter when the walk takes it: every form
/// does but a `LIKE`, whose range may hold rows the pattern does not match.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) struct Usable {
    pub(in crate::sql) column: usize,
    pub(in crate::sql) gives: Gives,
    pub(in crate::sql) leaves: bool,
}

/// `conjunct` as a usable conjunct on one of `columns`, the table's, or `None`. The
/// `collations` give a `LIKE`'s stem its end.
#[cfg_attr(not(test), allow(dead_code))]
pub(in crate::sql) fn usable(
    conjunct: &Bound,
    columns: &[Column],
    collations: &Collations,
) -> Option<Usable> {
    usable_at(conjunct, 0, columns, collations)
}

/// The position among the table's `len` columns of `bound`, if it is a column of the
/// table, whose columns start at `start` in the row the conjunct reads.
fn own(bound: &Bound, start: usize, len: usize) -> Option<usize> {
    match bound {
        Bound::Column(p) if (start..start + len).contains(p) => Some(p - start),
        _ => None,
    }
}

/// [`usable`] for a table whose columns start at `start` in the row the conjunct reads
/// (`docs/sql-joins-plan.md`, section 9): a column of another source in the conjunct
/// leaves it not usable here.
pub(in crate::sql) fn usable_at(
    conjunct: &Bound,
    start: usize,
    columns: &[Column],
    collations: &Collations,
) -> Option<Usable> {
    let n = columns.len();
    let (column, gives) = match conjunct {
        Bound::Compare {
            op,
            left,
            right,
            by,
            ..
        } => match (own(left, start, n), &**left, own(right, start, n), &**right) {
            (Some(c), _, _, Bound::Const(k)) => (c, gives(*op, cut(&columns[c], k, by)?)?),
            (_, Bound::Const(k), Some(c), _) => {
                (c, gives(reversed(*op), cut(&columns[c], k, by)?)?)
            }
            _ => return None,
        },
        Bound::Between {
            operand,
            low,
            high,
            negated: false,
            by,
            ..
        } => {
            let (Some(c), Bound::Const(lo), Bound::Const(hi)) =
                (own(operand, start, n), &**low, &**high)
            else {
                return None;
            };
            let column = &columns[c];
            let Some(Gives::Lower(lower)) = gives(CompareOp::GtEq, cut(column, lo, &by[0])?) else {
                unreachable!("`>=` gives a lower bound");
            };
            let Some(Gives::Upper(upper)) = gives(CompareOp::LtEq, cut(column, hi, &by[1])?) else {
                unreachable!("`<=` gives an upper bound");
            };
            (c, Gives::Both(lower, upper))
        }
        Bound::In {
            operand,
            list,
            negated: false,
            ..
        } => {
            let c = own(operand, start, n)?;
            let column = &columns[c];
            let mut points = Vec::new();
            for (element, by) in list.iter() {
                let Bound::Const(k) = element else {
                    return None;
                };
                if !in_order(column, by) {
                    return None;
                }
                // A NULL element equals no value: `c IN (1, NULL)` is TRUE where
                // `c = 1` is.
                if k.is_null() {
                    continue;
                }
                match cut(column, k, by)? {
                    Cut::At(v) => points.push(v),
                    Cut::Before(_) | Cut::After(_) => {}
                }
            }
            (c, Gives::Points(points))
        }
        Bound::IsNull { operand, negated } => {
            let c = own(operand, start, n)?;
            let gives = if *negated {
                Gives::Lower(Limit::excluded(Value::Null))
            } else {
                Gives::Points(vec![Value::Null])
            };
            (c, gives)
        }
        Bound::Column(_) | Bound::Not(_) | Bound::IsBoolean { .. } => {
            return boolean_points(conjunct, start, columns);
        }
        Bound::Row(form) => {
            return match &**form {
                RowForm::In {
                    operand,
                    list,
                    negated: false,
                    ..
                } => row_points(operand, list, start, columns),
                RowForm::Between {
                    operand,
                    low,
                    high,
                    negated: false,
                    ..
                } => row_between(operand, low, high, start, columns),
                form => row_bound(form, start, columns),
            };
        }
        // A `LIKE` whose pattern was read, with a stem, in the column's own collation:
        // from the stem, included, to its end, not included, or with no end, up.
        Bound::Like {
            value,
            pattern,
            negated: false,
            collation,
            ..
        } => {
            let (Some(c), Pattern::Read(parts)) = (own(value, start, n), &**pattern) else {
                return None;
            };
            if own_collation(&columns[c]) != Some(collation.as_str()) {
                return None;
            }
            let stem = stem(parts);
            if stem.is_empty() {
                return None;
            }
            let lower = Limit::included(Value::text(stem.as_str()));
            let gives = match collations.stem_end(collation, &stem)? {
                Some(end) => Gives::Both(lower, Limit::excluded(Value::text(end))),
                None => Gives::Lower(lower),
            };
            return Some(Usable {
                column: c,
                gives,
                leaves: false,
            });
        }
        _ => return None,
    };
    Some(Usable {
        column,
        gives,
        leaves: true,
    })
}

/// A BOOLEAN column of the table whose columns start at `start` as points
/// (`docs/sql-conditions-plan.md`, section 7): the bare column the point TRUE, `NOT` it
/// FALSE, `IS TRUE` and `IS FALSE` their value, and `IS NOT TRUE` and `IS NOT FALSE` the
/// other value and NULL: the values for which the conjunct is TRUE, so that it leaves the
/// filter.
fn boolean_points(conjunct: &Bound, start: usize, columns: &[Column]) -> Option<Usable> {
    let (operand, points) = match conjunct {
        Bound::Column(_) => (conjunct, vec![Value::Boolean(true)]),
        Bound::Not(operand) => (&**operand, vec![Value::Boolean(false)]),
        Bound::IsBoolean {
            operand,
            value,
            negated: false,
        } => (&**operand, vec![Value::Boolean(*value)]),
        Bound::IsBoolean {
            operand,
            value,
            negated: true,
        } => (&**operand, vec![Value::Boolean(!*value), Value::Null]),
        _ => return None,
    };
    let c = own(operand, start, columns.len())?;
    (columns[c].ty() == Type::Boolean).then_some(Usable {
        column: c,
        gives: Gives::Points(points),
        leaves: true,
    })
}

/// `form` as a row bound of the table whose columns start at `start`
/// (`docs/sql-row-values-plan.md`, section 7): a comparison by `<`, `<=`, `>` or `>=` of a
/// row of the table's bare columns and a row of constants, on either side. Its key is the
/// constants from the left, each cut to its column's type, for as long as the pair is in
/// its column's order and its cut is a value of the column's type:
///
/// - every pair in the key: from or to it, excluded for `>` and `<`;
/// - a NULL constant: after, or before, every entry that starts with the key so far;
/// - a constant between two values of its column's type: the key and the bound the pair
///   gives there by the cut;
/// - a pair out of its column's order: the key so far, included, and the conjunct stays
///   in the filter;
/// - the first constant NULL: no row, points of none; the first pair out of its order:
///   not usable.
///
/// A lower bound leaves the filter but where a pair out of its order ended the key: every
/// entry after its place makes the comparison TRUE, and no other row does. An upper bound
/// stays: the range to its place holds the entries equal to the key's first columns with a
/// NULL after them, for which it is NULL.
fn row_bound(form: &RowForm, start: usize, columns: &[Column]) -> Option<Usable> {
    let RowForm::Compare {
        op,
        left,
        right,
        by,
        ..
    } = form
    else {
        return None;
    };
    let n = columns.len();
    let own_row =
        |row: &[Bound]| -> Option<Vec<usize>> { row.iter().map(|b| own(b, start, n)).collect() };
    let constants = |row: &'_ [Bound]| -> Option<Vec<Value>> {
        (row.iter())
            .map(|b| match b {
                Bound::Const(k) => Some(k.clone()),
                _ => None,
            })
            .collect()
    };
    let (row, keys, op) = match (own_row(left), constants(right)) {
        (Some(row), Some(keys)) => (row, keys, *op),
        _ => (own_row(right)?, constants(left)?, reversed(*op)),
    };
    let by: Vec<&By> = by.iter().collect();
    let Some((bound, exact)) = row_side(&row, &keys, op, &by, columns)? else {
        return Some(Usable {
            column: row[0],
            gives: Gives::Points(Vec::new()),
            leaves: true,
        });
    };
    Some(Usable {
        column: row[0],
        leaves: bound.lower && exact,
        gives: Gives::Row(Box::new(bound)),
    })
}

/// A row `BETWEEN` of the table whose columns start at `start` and constants, not negated:
/// its two sides as [`row_bound`] makes each, `>=` the low bound and `<=` the high one, as
/// one conjunct that stays in the filter. A side whose first constant is NULL makes it TRUE
/// for no row: points of none.
fn row_between(
    operand: &[Bound],
    low: &[(Bound, By)],
    high: &[(Bound, By)],
    start: usize,
    columns: &[Column],
) -> Option<Usable> {
    let n = columns.len();
    let row: Vec<usize> = (operand.iter())
        .map(|b| own(b, start, n))
        .collect::<Option<_>>()?;
    let side = |bound: &[(Bound, By)], op| {
        let keys: Vec<Value> = (bound.iter())
            .map(|(b, _)| match b {
                Bound::Const(k) => Some(k.clone()),
                _ => None,
            })
            .collect::<Option<_>>()?;
        let by: Vec<&By> = bound.iter().map(|(_, by)| by).collect();
        row_side(&row, &keys, op, &by, columns)
    };
    let (Some((lower, _)), Some((upper, _))) =
        (side(low, CompareOp::GtEq)?, side(high, CompareOp::LtEq)?)
    else {
        return Some(Usable {
            column: row[0],
            gives: Gives::Points(Vec::new()),
            leaves: true,
        });
    };
    Some(Usable {
        column: row[0],
        gives: Gives::RowBetween(Box::new([lower, upper])),
        leaves: false,
    })
}

/// One side of a row bound, the row's columns `row` against the constants `keys` by `op`
/// (`<`, `<=`, `>` or `>=`), as [`row_bound`] says: `None` where the first pair is out of
/// its column's order (not usable); `Some(None)` where the first constant is NULL (no
/// row); else the bound and whether its key was ended by nothing but a NULL or a cut.
fn row_side(
    row: &[usize],
    keys: &[Value],
    op: CompareOp,
    by: &[&By],
    columns: &[Column],
) -> Option<Option<(RowBound, bool)>> {
    if !in_order(&columns[row[0]], by[0]) {
        return None;
    }
    if keys[0].is_null() {
        return Some(None);
    }
    let lower = matches!(op, CompareOp::Gt | CompareOp::GtEq);
    let mut key = Vec::with_capacity(keys.len());
    let mut included = matches!(op, CompareOp::GtEq | CompareOp::LtEq);
    let mut exact = true;
    for (i, ((&c, k), &by)) in row.iter().zip(keys).zip(by).enumerate() {
        let column = &columns[c];
        if k.is_null() {
            included = false;
            break;
        }
        let Some(cut) = cut(column, k, by) else {
            if i == 0 {
                return None;
            }
            (included, exact) = (true, false);
            break;
        };
        match cut {
            Cut::At(v) => key.push(v),
            cut => {
                let (Some(Gives::Lower(limit)) | Some(Gives::Upper(limit))) = gives(op, cut) else {
                    unreachable!("an order's comparison gives a bound");
                };
                key.push(limit.value);
                included = limit.included;
                break;
            }
        }
    }
    let bound = RowBound {
        lower,
        rest: row[1..].to_vec(),
        key,
        included,
    };
    Some(Some((bound, exact)))
}

/// `(c1, ...) IN ((k11, ...), ...)` as row points of the table whose columns start at
/// `start` (`docs/sql-row-values-plan.md`, section 7): every element of the operand a bare
/// column of the table, none twice, every element of every row a constant and every pair
/// in its column's order; a row that holds a NULL, or a constant that is no value of its
/// column's type, left out, since it equals no row.
fn row_points(
    operand: &[Bound],
    list: &[Vec<(Bound, By)>],
    start: usize,
    columns: &[Column],
) -> Option<Usable> {
    let n = columns.len();
    let row: Vec<usize> = operand
        .iter()
        .map(|b| own(b, start, n))
        .collect::<Option<_>>()?;
    if (1..row.len()).any(|i| row[..i].contains(&row[i])) {
        return None;
    }
    let mut rows = Vec::with_capacity(list.len());
    for elements in list {
        let mut values = Vec::with_capacity(row.len());
        let mut equals_none = false;
        for (&c, (element, by)) in row.iter().zip(elements) {
            let Bound::Const(k) = element else {
                return None;
            };
            if !in_order(&columns[c], by) {
                return None;
            }
            match cut(&columns[c], k, by) {
                Some(Cut::At(v)) => values.push(v),
                _ => equals_none = true,
            }
        }
        if !equals_none {
            rows.push(values);
        }
    }
    Some(Usable {
        column: row[0],
        gives: Gives::RowPoints(Box::new(RowPoints { columns: row, rows })),
        leaves: true,
    })
}

/// The run of the index's columns from position `from` that are columns of `row`, a row of
/// the table's columns: the positions in `row` of the index's columns there, in the
/// index's order, as far as each is one of the row's, none twice.
fn run_of(at: &[Option<usize>], from: usize, row: &[usize]) -> Vec<usize> {
    let mut run: Vec<usize> = Vec::new();
    for column in &at[from..] {
        match column.and_then(|c| row.iter().position(|&r| r == c)) {
            Some(p) if !run.contains(&p) => run.push(p),
            _ => break,
        }
    }
    run
}

/// The rows of `rows` (each in the row's order) on the run `run` of the index's columns
/// from position `from`: each cut to those columns in the index's order, sorted in the
/// index's order, each once.
fn on_run(
    rows: impl Iterator<Item = Vec<Value>>,
    run: &[usize],
    at: &[Option<usize>],
    from: usize,
    columns: &[Column],
    collations: &Collations,
) -> Vec<Vec<Value>> {
    let order = |a: &Vec<Value>, b: &Vec<Value>| {
        for (k, (x, y)) in a.iter().zip(b).enumerate() {
            let column = &columns[at[from + k].expect("a run's column is the index's")];
            let o = collations
                .compare(own_collation(column), x, y)
                .expect("values of the column's type, in a collation the handle has");
            if o != Ordering::Equal {
                return o;
            }
        }
        Ordering::Equal
    };
    let mut keys: Vec<Vec<Value>> = rows
        .map(|r| run.iter().map(|&p| r[p].clone()).collect())
        .collect();
    keys.sort_by(order);
    keys.dedup_by(|a, b| order(a, b) == Ordering::Equal);
    keys
}

/// `op` with its operands swapped: `k < c` is `c > k`.
fn reversed(op: CompareOp) -> CompareOp {
    match op {
        CompareOp::Lt => CompareOp::Gt,
        CompareOp::LtEq => CompareOp::GtEq,
        CompareOp::Gt => CompareOp::Lt,
        CompareOp::GtEq => CompareOp::LtEq,
        CompareOp::Eq | CompareOp::NotEq => op,
    }
}

/// The collation of `column`'s order: its own for TEXT, `None` for the other types.
pub(in crate::sql) fn own_collation(column: &Column) -> Option<&str> {
    (column.ty() == Type::Text).then(|| column.collation().unwrap_or(DEFAULT_COLLATION))
}

/// Whether a comparison with `column` by `by` is in the order the column's indexes
/// keep: two values of its type in its own collation, or an INTEGER against a REAL,
/// whose constant the cut places in the column's order.
fn in_order(column: &Column, by: &By) -> bool {
    match by {
        By::Index(collation) => collation.as_deref() == own_collation(column),
        By::Numbers => matches!(column.ty(), Type::Integer | Type::Real),
    }
}

/// The cut of the constant `k` compared with `column` by `by`: `None` for a NULL, for
/// an order other than the column's, or for a value `by` does not compare with it.
fn cut(column: &Column, k: &Value, by: &By) -> Option<Cut> {
    if k.is_null() || !in_order(column, by) {
        return None;
    }
    let ty = column.ty();
    match by {
        By::Index(_) => (k.type_of() == Some(ty)).then(|| Cut::At(k.clone())),
        By::Numbers => {
            if k.type_of() == Some(ty) {
                return None;
            }
            Cut::of(ty, k)
        }
    }
}

/// What the walk of one index took (section 4).
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) struct Walk {
    /// The points of each of the index's first columns that has them, each column's
    /// kept once and in the column's order.
    pub(in crate::sql) points: Vec<Vec<Value>>,
    /// The bounds on the next column.
    pub(in crate::sql) lower: Option<Limit>,
    pub(in crate::sql) upper: Option<Limit>,
    /// The rest of a row bound's key after the next column's value, on the columns after
    /// it (`docs/sql-row-values-plan.md`, section 7): none for a bound of one value.
    pub(in crate::sql) lower_rest: Vec<Value>,
    pub(in crate::sql) upper_rest: Vec<Value>,
    /// Points of several columns (the same section): where they stand among the columns
    /// with points, and their keys, one range each, which multiply with the points of
    /// the other columns and not with one another. `points` holds each of their columns'
    /// values all the same, for the rank and for the columns held to one point.
    pub(in crate::sql) joint: Vec<Joint>,
    /// The positions of the conjuncts the ranges answer, which leave the filter, in
    /// the order written: a `LIKE` that gives a bound is not among them.
    pub(in crate::sql) answered: Vec<usize>,
}

/// Points of several columns: from the column with points at `at`, `width` columns, and
/// the keys of those columns, each a point of all of them.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) struct Joint {
    pub(in crate::sql) at: usize,
    pub(in crate::sql) width: usize,
    pub(in crate::sql) keys: Vec<Vec<Value>>,
}

impl Walk {
    /// Whether it took anything: points, or a bound.
    pub(in crate::sql) fn took(&self) -> bool {
        !self.points.is_empty() || self.lower.is_some() || self.upper.is_some()
    }

    /// The ranges its points make: the product of each column's points, points of
    /// several columns counted once for all their columns.
    pub(in crate::sql) fn ranges_count(&self) -> usize {
        let mut count = 1usize;
        let mut j = 0;
        while j < self.points.len() {
            match self.joint.iter().find(|g| g.at == j) {
                Some(g) => {
                    count = count.saturating_mul(g.keys.len());
                    j += g.width;
                }
                None => {
                    count = count.saturating_mul(self.points[j].len());
                    j += 1;
                }
            }
        }
        count
    }

    /// Points of several columns, `keys` on the `run.len()` columns from `at`, the
    /// columns with points so far: each column's values among them as its points too.
    fn push_joint(
        &mut self,
        keys: Vec<Vec<Value>>,
        width: usize,
        order: impl Fn(usize, &Value, &Value) -> Ordering,
    ) {
        let at = self.points.len();
        for k in 0..width {
            let mut values: Vec<Value> = keys.iter().map(|key| key[k].clone()).collect();
            values.sort_by(|a, b| order(k, a, b));
            values.dedup_by(|a, b| order(k, a, b) == Ordering::Equal);
            self.points.push(values);
        }
        self.joint.push(Joint { at, width, keys });
    }
}

/// The walk of `index` over the conjuncts, `usable[i]` the `i`th conjunct as a usable
/// one, on the table's `columns`, in the handle's `collations`, which have every
/// collation of the index. `None` if it took nothing.
pub(in crate::sql) fn walk(
    index: &Index,
    columns: &[Column],
    usable: &[Option<Usable>],
    collations: &Collations,
) -> Option<Walk> {
    let mut walk = Walk::empty();
    let mut ranges = 1;
    // The table's column at each of the index's positions.
    let at = positions(index, columns);
    // The conjuncts of row points taken: each is taken once.
    let mut taken: Vec<usize> = Vec::new();
    let mut j = 0;
    while j < at.len() {
        // `tables` refuses to drop a column an index names.
        let Some(c) = at[j] else {
            break;
        };
        let order = |a: &Value, b: &Value| {
            collations
                .compare(own_collation(&columns[c]), a, b)
                .expect("values of the column's type, in a collation the handle has")
        };
        let on_column = || {
            usable
                .iter()
                .enumerate()
                .filter_map(move |(i, u)| u.as_ref().filter(|u| u.column == c).map(|u| (i, u)))
        };
        let key_order = |k: usize, a: &Value, b: &Value| {
            let column = at[j + k].expect("a key's column is the index's");
            collations
                .compare(own_collation(&columns[column]), a, b)
                .expect("values of the column's type, in a collation the handle has")
        };
        // The first conjunct written that gives points: the column's own, or row points
        // of a row that holds it (`docs/sql-row-values-plan.md`, section 7), on the run of
        // the index's columns from here that are the row's.
        let first = usable.iter().enumerate().find_map(|(i, u)| {
            let u = u.as_ref()?;
            match &u.gives {
                Gives::Points(points) if u.column == c => Some((i, Ok(points))),
                Gives::RowPoints(row) if row.columns.contains(&c) && !taken.contains(&i) => {
                    Some((i, Err(row)))
                }
                _ => None,
            }
        });
        match first {
            // The column's points met (`docs/sql-conditions-plan.md`, section 6): those
            // every conjunct of points on it has, cut by each of its bounds that leaves the
            // filter; each of them answered. The 64 is counted after.
            Some((_, Ok(_))) => {
                let (points, met) = met_points(on_column(), order);
                if ranges * points.len() > MAX_RANGES {
                    break;
                }
                ranges *= points.len();
                walk.points.push(points);
                walk.answered.extend(met);
                j += 1;
                continue;
            }
            Some((i, Err(row))) => {
                let run = run_of(&at, j, &row.columns);
                let keys = on_run(row.rows.iter().cloned(), &run, &at, j, columns, collations);
                if ranges * keys.len() > MAX_RANGES {
                    break;
                }
                ranges *= keys.len();
                walk.push_joint(keys, run.len(), key_order);
                taken.push(i);
                if run.len() == row.columns.len() {
                    walk.answered.push(i);
                }
                j += run.len();
                continue;
            }
            None => {}
        }
        // The tightest bounds. Every bound on the column leaves the filter but a
        // `LIKE`'s: the ranges hold the tightest of each side exactly, and give no row
        // that is NULL in the column, so every looser bound, a `BETWEEN`'s included, is
        // TRUE for every row they give. A `LIKE`'s range may hold rows its pattern does
        // not match, so it stays (`docs/sql-functions-plan.md`, section 10). A row bound
        // (`docs/sql-row-values-plan.md`, section 7) is compared with the others as places
        // in the index's order, and leaves only where the walk takes its whole key.
        let mut lower: Option<Place> = None;
        let mut upper: Option<Place> = None;
        // A row bound's place: its key cut to the index's next columns, as far as they
        // are the row's next, and included where it is cut; and whether it was taken whole.
        let row_place = |row: &RowBound| {
            let run = 1
                + (row.rest.iter().zip(&at[j + 1..]))
                    .take_while(|(r, c)| Some(**r) == **c)
                    .count();
            let (key, included, whole) = if row.key.len() > run {
                (row.key[..run].to_vec(), true, false)
            } else {
                (row.key.clone(), row.included, true)
            };
            let place = if row.lower {
                Place::lower(key, included)
            } else {
                Place::upper(key, included)
            };
            (place, whole)
        };
        for (i, u) in on_column() {
            let (lo, hi, whole) = match &u.gives {
                Gives::Lower(lo) => (
                    Some(Place::lower(vec![lo.value.clone()], lo.included)),
                    None,
                    true,
                ),
                Gives::Upper(hi) => (
                    None,
                    Some(Place::upper(vec![hi.value.clone()], hi.included)),
                    true,
                ),
                Gives::Both(lo, hi) => (
                    Some(Place::lower(vec![lo.value.clone()], lo.included)),
                    Some(Place::upper(vec![hi.value.clone()], hi.included)),
                    true,
                ),
                Gives::Row(row) => {
                    let (place, whole) = row_place(row);
                    if row.lower {
                        (Some(place), None, whole)
                    } else {
                        (None, Some(place), whole)
                    }
                }
                Gives::RowBetween(both) => {
                    let [lower, upper] = &**both;
                    (Some(row_place(lower).0), Some(row_place(upper).0), false)
                }
                Gives::Points(_) => unreachable!("the column has no points"),
                // Row points that hold the column and were taken before it.
                Gives::RowPoints(_) => continue,
            };
            if let Some(lo) = lo
                && lower
                    .as_ref()
                    .is_none_or(|cur| lo.cmp(cur, key_order) == Ordering::Greater)
            {
                lower = Some(lo);
            }
            if let Some(hi) = hi
                && upper
                    .as_ref()
                    .is_none_or(|cur| hi.cmp(cur, key_order) == Ordering::Less)
            {
                upper = Some(hi);
            }
            if u.leaves && whole {
                walk.answered.push(i);
            }
        }
        if let Some(lower) = lower {
            let (limit, rest) = lower.into_limit(true);
            (walk.lower, walk.lower_rest) = (Some(limit), rest);
        }
        if let Some(upper) = upper {
            let (limit, rest) = upper.into_limit(false);
            (walk.upper, walk.upper_rest) = (Some(limit), rest);
        }
        break;
    }
    walk.answered.sort_unstable();
    walk.took().then_some(walk)
}

/// A column's points met (`docs/sql-conditions-plan.md`, section 6), over `on_column`,
/// the usable conjuncts on it and their positions, the first of points among them its
/// own: the values every conjunct of points has, each kept once and in the column's
/// `order`, then those inside each bound that leaves the filter (`Lower`, `Upper` and
/// `Both`, a `LIKE`'s and a row bound's left out, which cut nothing). A NULL point, which
/// only `IS NULL` gives, is outside every bound. With the positions of the conjuncts they
/// answer: every conjunct of points and every bound that cut.
fn met_points<'u>(
    on_column: impl Iterator<Item = (usize, &'u Usable)> + Clone,
    order: impl Fn(&Value, &Value) -> Ordering,
) -> (Vec<Value>, Vec<usize>) {
    let mut met = Vec::new();
    let mut points: Option<Vec<Value>> = None;
    for (i, u) in on_column.clone() {
        let Gives::Points(these) = &u.gives else {
            continue;
        };
        let mut these = these.clone();
        these.sort_by(&order);
        these.dedup_by(|a, b| order(a, b) == Ordering::Equal);
        points = Some(match points {
            None => these,
            Some(have) => (have.into_iter())
                .filter(|v| these.binary_search_by(|x| order(x, v)).is_ok())
                .collect(),
        });
        met.push(i);
    }
    let mut points = points.expect("the column's first conjunct of points is among them");
    for (i, u) in on_column {
        let (lower, upper) = match &u.gives {
            Gives::Lower(lower) => (Some(lower), None),
            Gives::Upper(upper) => (None, Some(upper)),
            Gives::Both(lower, upper) => (Some(lower), Some(upper)),
            _ => continue,
        };
        if !u.leaves {
            continue;
        }
        points.retain(|p| {
            let above = lower.is_none_or(|lo| {
                // "After NULL", from `IS NOT NULL`: every value that is not NULL.
                lo.value.is_null()
                    || match order(p, &lo.value) {
                        Ordering::Greater => true,
                        Ordering::Equal => lo.included,
                        Ordering::Less => false,
                    }
            });
            let below = upper.is_none_or(|hi| match order(p, &hi.value) {
                Ordering::Less => true,
                Ordering::Equal => hi.included,
                Ordering::Greater => false,
            });
            !p.is_null() && above && below
        });
        met.push(i);
    }
    if met.len() > 1 {
        note::fired(Rule::Met);
    }
    (points, met)
}

/// A bound's place in an index's order, from the column the walk takes it at: a key of
/// that column's values and the next columns', and whether the place is after every
/// entry that starts with the key, or before them all. A lower bound included and an
/// upper one excluded are before; a lower excluded and an upper included after.
struct Place {
    key: Vec<Value>,
    after: bool,
}

impl Place {
    fn lower(key: Vec<Value>, included: bool) -> Self {
        Self {
            key,
            after: !included,
        }
    }

    fn upper(key: Vec<Value>, included: bool) -> Self {
        Self {
            key,
            after: included,
        }
    }

    /// How it stands against `other` in the index's order, `order` comparing the values
    /// at a key's position: by the first value that differs; a key that is the other's
    /// first values is before it, or after it where its place is after; equal keys by
    /// their sides. So of a lower bound and an upper one, on one value, an excluded one is
    /// the tighter.
    fn cmp(&self, other: &Place, order: impl Fn(usize, &Value, &Value) -> Ordering) -> Ordering {
        for (k, (a, b)) in self.key.iter().zip(&other.key).enumerate() {
            match order(k, a, b) {
                Ordering::Equal => {}
                o => return o,
            }
        }
        match self.key.len().cmp(&other.key.len()) {
            Ordering::Equal => self.after.cmp(&other.after),
            Ordering::Less if self.after => Ordering::Greater,
            Ordering::Less => Ordering::Less,
            Ordering::Greater if other.after => Ordering::Less,
            Ordering::Greater => Ordering::Greater,
        }
    }

    /// As a [`Walk`]'s bound: its first value's limit, included as a `lower` bound or
    /// an upper one says, and the rest of its key.
    fn into_limit(self, lower: bool) -> (Limit, Vec<Value>) {
        let mut key = self.key.into_iter();
        let value = key.next().expect("a key of one value at least");
        let included = self.after != lower;
        (Limit { value, included }, key.collect())
    }
}

/// The table's column at each of `index`'s positions.
fn positions(index: &Index, columns: &[Column]) -> Vec<Option<usize>> {
    (index.columns().iter())
        .map(|name| columns.iter().position(|column| column.name() == name))
        .collect()
}

impl Walk {
    /// A walk that took nothing yet.
    fn empty() -> Self {
        Walk {
            points: Vec::new(),
            lower: None,
            upper: None,
            lower_rest: Vec::new(),
            upper_rest: Vec::new(),
            joint: Vec::new(),
            answered: Vec::new(),
        }
    }
}

/// The ranges of a walk (section 4's table): one for each combination of points, in
/// the index's order; points of several columns one each, not one for each combination
/// of their columns' values.
pub(in crate::sql) fn ranges(walk: &Walk) -> Vec<Range> {
    let mut keys: Vec<Vec<Value>> = vec![Vec::new()];
    let mut j = 0;
    while j < walk.points.len() {
        match walk.joint.iter().find(|g| g.at == j) {
            Some(g) => {
                keys = (keys.iter())
                    .flat_map(|key| {
                        g.keys.iter().map(move |k| {
                            let mut key = key.clone();
                            key.extend(k.iter().cloned());
                            key
                        })
                    })
                    .collect();
                j += g.width;
            }
            None => {
                let points = &walk.points[j];
                keys = (keys.iter())
                    .flat_map(|key| points.iter().map(move |p| with(key, p)))
                    .collect();
                j += 1;
            }
        }
    }
    keys.into_iter()
        .map(|p| {
            let from = match (&walk.lower, &walk.upper) {
                (Some(lo), _) => {
                    let mut key = with(&p, &lo.value);
                    key.extend(walk.lower_rest.iter().cloned());
                    edge(key, lo.included)
                }
                // No lower bound: after the NULLs, which no upper bound holds.
                (None, Some(_)) => Edge::Excluded(with(&p, &Value::Null)),
                (None, None) => Edge::Included(p.clone()),
            };
            let to = match &walk.upper {
                Some(hi) => {
                    let mut key = with(&p, &hi.value);
                    key.extend(walk.upper_rest.iter().cloned());
                    edge(key, hi.included)
                }
                None if p.is_empty() => Edge::Unbounded,
                None => Edge::Included(p.clone()),
            };
            Range { from, to }
        })
        .collect()
}

/// `key` with `value` after its last.
fn with(key: &[Value], value: &Value) -> Vec<Value> {
    let mut key = key.to_vec();
    key.push(value.clone());
    key
}

fn edge(key: Vec<Value>, included: bool) -> Edge<Vec<Value>> {
    if included {
        Edge::Included(key)
    } else {
        Edge::Excluded(key)
    }
}

// Lookups (`docs/sql-joins-plan.md`, section 9): a later table of a join read through
// an index at ranges made for each outer row, from values that are constants or bare
// columns of an outer source.

/// A range's value before the read opens: a constant, a bare column of an outer source
/// at this position in the joined row, or (`docs/sql-subqueries-plan.md`, section 8) a
/// value known when the read opens.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) enum Operand {
    Const(Value),
    Outer(usize),
    /// The captured value of this number.
    Captured(usize),
    /// An uncorrelated scalar subquery's value, run when the read opens if it has not.
    Scalar(Box<Subquery>),
    /// A value known from the outer row (`docs/sql-new-reads-plan.md`, section 5): an
    /// expression over the columns of the tables before the step, a correlated scalar
    /// subquery's among them, evaluated when the read opens.
    Known(Box<Known>),
}

impl Operand {
    /// Whether it is known only when the read opens.
    fn waits(&self) -> bool {
        matches!(self, Operand::Captured(_) | Operand::Scalar(_))
    }
}

/// Where a value known from the outer row is (`docs/sql-new-reads-plan.md`, sections 5 and
/// 17): never a copy of an expression the plan holds elsewhere, so that no subquery's plan is
/// held twice.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) enum Known {
    /// The operand of the conjunct at this place among those [`look_up`] was given: until
    /// the lookup's reading is planned, which puts in one of the others.
    Pending(usize, Side),
    /// The expression itself, its conjunct out of the filter: one that cannot fail.
    Own(Box<Bound>),
    /// The operand of the conjunct at this place among the step's `joining` conjuncts
    /// (`plan::joining_conjuncts`), which it stays in.
    Joining(usize, Side),
}

/// Which operand of a conjunct a [`Known`] value is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::sql) enum Side {
    Left,
    Right,
    /// A `LIKE`'s pattern.
    Pattern,
}

impl Side {
    /// This operand of `conjunct`.
    pub(in crate::sql) fn of(self, conjunct: &Bound) -> &Bound {
        match (self, conjunct) {
            (Side::Left, Bound::Compare { left, .. }) => left,
            (Side::Right, Bound::Compare { right, .. }) => right,
            (Side::Pattern, Bound::Like { pattern, .. }) => match &**pattern {
                Pattern::Operands { pattern, .. } => pattern,
                Pattern::Read(_) => unreachable!("a stem's pattern is read for each row"),
            },
            (side, other) => unreachable!("{side:?} of {other:?}"),
        }
    }
}

impl Known {
    /// The expression, of `joining`, the step's, where it is there.
    pub(in crate::sql) fn bound<'a>(&'a self, joining: Option<&'a Bound>) -> &'a Bound {
        match self {
            Known::Own(bound) => bound,
            Known::Joining(k, side) => {
                let joining = joining.expect("a value in the step's joining conjuncts");
                side.of(&super::joining_conjuncts(joining)[*k])
            }
            Known::Pending(..) => unreachable!("a known value put in when its read is planned"),
        }
    }
}

/// What a usable conjunct gives on its column before the values the plan does not hold
/// are in.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) enum Form {
    /// Its values all constants: what it gives, as [`usable`] gives it.
    Gives(Gives),
    /// `column op value`, the value the outer column at this position, compared by `by`.
    Compare { op: CompareOp, value: usize, by: By },
    /// `column BETWEEN low AND high`, one of them not a constant at least.
    Between {
        low: Operand,
        high: Operand,
        by: Box<[By; 2]>,
    },
    /// `column IN (list)`, an element not a constant at least; a NULL constant left out.
    In(Vec<(Operand, By)>),
    /// `column op value`, the value a captured one or an uncorrelated scalar subquery's,
    /// compared by `by`.
    Value {
        op: CompareOp,
        value: Operand,
        by: By,
    },
    /// `column IN (subquery)`, uncorrelated, not negated: the set's values as points,
    /// read if they cost less than a scan.
    Set { subquery: Box<Subquery>, by: By },
    /// `(c1, ...) IN (subquery)`, uncorrelated, not negated (`docs/sql-row-values-plan.md`,
    /// section 7): a row set, its complete rows as points of several columns on the run
    /// of the index's columns the walk gives it, read if they cost less than a scan.
    RowSet {
        columns: Vec<usize>,
        subquery: Box<Subquery>,
        by: Vec<By>,
    },
    /// `column op ANY (subquery)` or `column op ALL (subquery)`
    /// (`docs/sql-quantified-plan.md`, section 7), uncorrelated, `op` one of `<`, `<=`,
    /// `>` and `>=`: one bound, from the least or the greatest of the subquery's values
    /// when the read opens.
    Quantified {
        subquery: Box<Subquery>,
        op: CompareOp,
        all: bool,
        by: By,
    },
    /// `column LIKE pattern [ESCAPE escape]`, the pattern a value known from the outer row
    /// and the escape a constant, in the column's own collation (`docs/sql-new-reads-plan.md`,
    /// section 5): the range from the pattern's stem to the stem's end, made for each outer
    /// row; never TRUE for a NULL pattern, and no bound where it has no stem. It stays in the
    /// filter.
    Stem {
        pattern: Operand,
        escape: Option<String>,
        collation: String,
    },
}

/// A usable conjunct of a later table (section 9): the position of its column among the
/// table's columns, what it gives there before the values are in, and whether it leaves
/// the filter when the walk takes it; and for a set or a row set, what a search of its
/// index reads, for the rule of the set when the read opens
/// (`docs/sql-heuristics-plan.md`, section 5): `None` where the plan's section is off,
/// the rule then pricing a search at `SEARCH`. Its `Debug` form leaves that out, as the
/// form before it, which the tests cut, had it.
#[derive(Clone, PartialEq)]
pub(in crate::sql) struct Template {
    pub(in crate::sql) column: usize,
    pub(in crate::sql) form: Form,
    pub(in crate::sql) leaves: bool,
    pub(in crate::sql) search: Option<choose::Searched>,
}

impl std::fmt::Debug for Template {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Template")
            .field("column", &self.column)
            .field("form", &self.form)
            .field("leaves", &self.leaves)
            .finish()
    }
}

impl Template {
    /// Whether it reads the joined row: a value of it is an outer column, so that its
    /// ranges are made for each outer row.
    pub(in crate::sql) fn has_outer(&self) -> bool {
        let outer = |o: &Operand| matches!(o, Operand::Outer(_) | Operand::Known(_));
        match &self.form {
            Form::Gives(_) | Form::Set { .. } | Form::RowSet { .. } | Form::Quantified { .. } => {
                false
            }
            Form::Compare { .. } => true,
            Form::Value { value, .. } | Form::Stem { pattern: value, .. } => outer(value),
            Form::Between { low, high, .. } => outer(low) || outer(high),
            Form::In(list) => list.iter().any(|(o, _)| outer(o)),
        }
    }

    /// Whether its value is known from the outer row (`docs/sql-new-reads-plan.md`, section
    /// 5): an expression's, or a stem's.
    pub(in crate::sql) fn is_known(&self) -> bool {
        matches!(
            &self.form,
            Form::Value {
                value: Operand::Known(_),
                ..
            } | Form::Stem { .. }
        )
    }

    /// Whether it may drop out of its walk when the read opens (section 5): a stem, which
    /// may have none, or a value known from the outer row that can fail, its conjunct left in
    /// the filter.
    pub(in crate::sql) fn may_drop(&self) -> bool {
        matches!(self.form, Form::Stem { .. }) || (self.is_known() && !self.leaves)
    }

    /// Whether a value of it is known only when the read opens: a captured value, an
    /// uncorrelated subquery's value or set (`docs/sql-subqueries-plan.md`, section 8).
    pub(in crate::sql) fn waits(&self) -> bool {
        match &self.form {
            Form::Gives(_) | Form::Compare { .. } | Form::Stem { .. } => false,
            Form::Value { value, .. } => value.waits(),
            Form::Set { .. } | Form::RowSet { .. } | Form::Quantified { .. } => true,
            Form::Between { low, high, .. } => low.waits() || high.waits(),
            Form::In(list) => list.iter().any(|(o, _)| o.waits()),
        }
    }

    /// Whether it is an `IN`'s set, or a row set that holds the column `c`.
    fn is_set_of(&self, c: usize) -> bool {
        match &self.form {
            Form::Set { .. } => self.column == c,
            Form::RowSet { columns, .. } => columns.contains(&c),
            _ => false,
        }
    }

    /// Whether it gives points, as `=` and `IN` do; a set is not counted so.
    fn gives_points(&self) -> bool {
        match &self.form {
            Form::Gives(gives) => matches!(gives, Gives::Points(_)),
            Form::Compare { op, .. } | Form::Value { op, .. } => *op == CompareOp::Eq,
            Form::Between { .. }
            | Form::Set { .. }
            | Form::RowSet { .. }
            | Form::Quantified { .. }
            | Form::Stem { .. } => false,
            Form::In(_) => true,
        }
    }

    /// The bounds it gives, lower and upper, if it gives no points.
    fn bounds(&self) -> (bool, bool) {
        match &self.form {
            Form::Gives(Gives::Points(_)) | Form::In(_) => (false, false),
            Form::Gives(Gives::Lower(_)) => (true, false),
            Form::Gives(Gives::Upper(_)) => (false, true),
            Form::Gives(Gives::Row(row)) => (row.lower, !row.lower),
            Form::Gives(Gives::RowBetween(_)) => (true, true),
            Form::Gives(Gives::RowPoints(_)) => (false, false),
            Form::RowSet { .. } => (true, true),
            Form::Gives(Gives::Both(..))
            | Form::Between { .. }
            | Form::Set { .. }
            | Form::Stem { .. } => (true, true),
            Form::Compare { op, .. } | Form::Value { op, .. } | Form::Quantified { op, .. } => {
                match op {
                    CompareOp::Gt | CompareOp::GtEq => (true, false),
                    CompareOp::Lt | CompareOp::LtEq => (false, true),
                    CompareOp::Eq | CompareOp::NotEq => (false, false),
                }
            }
        }
    }
}

/// `conjunct` as a usable conjunct of the table whose columns start at `start` in the
/// joined row, its values constants or columns of other sources, which the caller knows
/// to be outer: what [`usable_at`] takes, and besides it a comparison, a `BETWEEN` or an
/// `IN` whose value is a bare column of another source, a captured value or an
/// uncorrelated scalar subquery, and an `IN` of an uncorrelated subquery, in the order the
/// column's index keeps. A NULL constant leaves it not usable, as with one table; an
/// `IN`'s is left out. A correlated subquery, and an expression over captured values, is
/// never a value (`docs/sql-subqueries-plan.md`, assumption 21).
pub(in crate::sql) fn template(
    conjunct: &Bound,
    start: usize,
    columns: &[Column],
    collations: &Collations,
    known: Option<usize>,
) -> Option<Template> {
    if let Some(u) = usable_at(conjunct, start, columns, collations) {
        return Some(Template {
            column: u.column,
            form: Form::Gives(u.gives),
            leaves: u.leaves,
            search: None,
        });
    }
    let n = columns.len();
    let (column, form) = match conjunct {
        Bound::Compare {
            op,
            left,
            right,
            by,
            ..
        } if *op != CompareOp::NotEq => {
            let (c, op, other, side) = match (own(left, start, n), own(right, start, n)) {
                (Some(c), None) => (c, *op, &**right, Side::Right),
                (None, Some(c)) => (c, reversed(*op), &**left, Side::Left),
                _ => return None,
            };
            let by = by.clone();
            match operand(&columns[c], other, &by, start, n) {
                Some(Operand::Outer(value)) => (c, Form::Compare { op, value, by }),
                Some(Operand::Const(_)) => return None,
                Some(value) => (c, Form::Value { op, value, by }),
                // A value known from the outer row (`docs/sql-new-reads-plan.md`, section
                // 5): it leaves the filter only where it cannot fail.
                None => {
                    let i = known.filter(|_| is_known(other, start, n))?;
                    if !in_order(&columns[c], &by) {
                        return None;
                    }
                    let value = Operand::Known(Box::new(Known::Pending(i, side)));
                    return Some(Template {
                        column: c,
                        form: Form::Value { op, value, by },
                        leaves: !other.fails(),
                        search: None,
                    });
                }
            }
        }
        // A `LIKE` whose pattern is a value known from the outer row and whose escape is a
        // constant, in the column's own collation (`docs/sql-new-reads-plan.md`, section 5):
        // a stem made for each outer row; it stays in the filter.
        Bound::Like {
            value,
            pattern,
            negated: false,
            collation,
            ..
        } => {
            let i = known?;
            let Pattern::Operands { pattern, escape } = &**pattern else {
                return None;
            };
            let c = own(value, start, n)?;
            // A bare outer column is a pattern known from the outer row too.
            let outer = matches!(&**pattern, Bound::Column(p) if !(start..start + n).contains(p));
            if own_collation(&columns[c]) != Some(collation.as_str())
                || !(outer || is_known(pattern, start, n))
            {
                return None;
            }
            let escape = match escape.as_deref() {
                None => None,
                Some(Bound::Const(Value::Text(e))) => Some(e.clone()),
                Some(_) => return None,
            };
            return Some(Template {
                column: c,
                form: Form::Stem {
                    pattern: Operand::Known(Box::new(Known::Pending(i, Side::Pattern))),
                    escape,
                    collation: collation.clone(),
                },
                leaves: false,
                search: None,
            });
        }
        Bound::Between {
            operand: x,
            low,
            high,
            negated: false,
            by,
            ..
        } => {
            let c = own(x, start, n)?;
            let low = operand(&columns[c], low, &by[0], start, n)?;
            let high = operand(&columns[c], high, &by[1], start, n)?;
            let by = by.clone();
            (c, Form::Between { low, high, by })
        }
        Bound::In {
            operand: x,
            list,
            negated: false,
            ..
        } => {
            let c = own(x, start, n)?;
            let column = &columns[c];
            let mut values = Vec::with_capacity(list.len());
            for (element, by) in list.iter() {
                if !in_order(column, by) {
                    return None;
                }
                if matches!(element, Bound::Const(k) if k.is_null()) {
                    continue;
                }
                values.push((operand(column, element, by, start, n)?, by.clone()));
            }
            (c, Form::In(values))
        }
        Bound::InSubquery {
            operand: x,
            subquery,
            by,
            negated: false,
            ..
        } if !subquery.is_correlated() => {
            let c = own(x, start, n)?;
            if !in_order(&columns[c], by) {
                return None;
            }
            // The set stays in the filter, so that not reading its ranges loses nothing.
            return Some(Template {
                column: c,
                form: Form::Set {
                    subquery: subquery.clone(),
                    by: by.clone(),
                },
                leaves: false,
                search: None,
            });
        }
        // `c op ANY (subquery)` or `c op ALL (subquery)` (`docs/sql-quantified-plan.md`,
        // section 7): its range holds exactly the rows it is TRUE for, so it leaves the
        // filter.
        // `(c1, ...) IN (subquery)` (`docs/sql-row-values-plan.md`, section 7): a row set,
        // which stays in the filter, as a set does.
        Bound::Row(form) => {
            let RowForm::InSubquery {
                operand,
                subquery,
                by,
                negated: false,
                ..
            } = &**form
            else {
                return None;
            };
            if subquery.is_correlated() {
                return None;
            }
            let row: Vec<usize> = operand
                .iter()
                .map(|b| own(b, start, n))
                .collect::<Option<_>>()?;
            if (1..row.len()).any(|i| row[..i].contains(&row[i])) {
                return None;
            }
            if !row.iter().zip(by).all(|(&c, by)| in_order(&columns[c], by)) {
                return None;
            }
            return Some(Template {
                column: row[0],
                form: Form::RowSet {
                    columns: row,
                    subquery: subquery.clone(),
                    by: by.clone(),
                },
                leaves: false,
                search: None,
            });
        }
        Bound::Quantified { operand, rest: q }
            if !q.subquery.is_correlated()
                && matches!(
                    q.op,
                    CompareOp::Lt | CompareOp::LtEq | CompareOp::Gt | CompareOp::GtEq
                ) =>
        {
            let c = own(operand, start, n)?;
            if !in_order(&columns[c], &q.by) {
                return None;
            }
            let form = Form::Quantified {
                subquery: q.subquery.clone(),
                op: q.op,
                all: q.all,
                by: q.by.clone(),
            };
            (c, form)
        }
        _ => return None,
    };
    Some(Template {
        column,
        form,
        leaves: true,
        search: None,
    })
}

/// A range's value from `bound`, compared with `column` by `by` in the order its index
/// keeps: a constant that is not NULL, a bare column of another source, a captured
/// value, or an uncorrelated scalar subquery. The table's columns, `n` of them, start at
/// `start`.
fn operand(column: &Column, bound: &Bound, by: &By, start: usize, n: usize) -> Option<Operand> {
    if !in_order(column, by) {
        return None;
    }
    match bound {
        Bound::Const(k) => {
            cut(column, k, by)?;
            Some(Operand::Const(k.clone()))
        }
        Bound::Column(p) if own(bound, start, n).is_none() => Some(Operand::Outer(*p)),
        Bound::Outer(k) => Some(Operand::Captured(*k)),
        Bound::Scalar(subquery) if !subquery.is_correlated() => {
            Some(Operand::Scalar(subquery.clone()))
        }
        _ => None,
    }
}

/// Whether `bound` is a value known from the outer row (`docs/sql-new-reads-plan.md`,
/// section 5) of a table whose columns, `n` of them, start at `start`: it reads a column of
/// another source and none of this one's, and is not a bare column or a constant, which
/// [`operand`] takes. Captured values and constants may stand in it, and a correlated scalar
/// subquery is one.
fn is_known(bound: &Bound, start: usize, n: usize) -> bool {
    let columns = bound.columns();
    !matches!(bound, Bound::Column(_) | Bound::Const(_))
        && !columns.is_empty()
        && columns.iter().all(|&p| !(start..start + n).contains(&p))
}

/// What the walk of one index takes of a later table's templates, the values aside
/// (section 9): the choices [`walk`] makes, which rest on the conjuncts' forms alone,
/// and the 64 counted before the values are known.
#[derive(Debug, Clone, PartialEq)]
struct Shape {
    /// The positions of the templates taken: the points one of each first column, then
    /// every one on the next column.
    taken: Vec<usize>,
    /// The columns with points.
    points: usize,
    lower: bool,
    upper: bool,
    /// The positions of the templates that leave the filter, in the order written.
    answered: Vec<usize>,
    /// The most ranges the values can make, a set's not counted.
    ranges: usize,
    /// Whether it takes a set, whose column ends the walk.
    set: bool,
    /// The columns of the key its searches compare (`docs/sql-heuristics-plan.md`, section
    /// 5): its columns with points, then a set's one column, a row set's run of the index's
    /// columns, or the most of its bounds' keys (a row bound's cut as the walk cuts it).
    columns: usize,
}

/// The shape of `index`'s walk over `templates`: as [`walk`], a column's points counted
/// as there where every value is a constant, and by the number of its values where one is
/// not, before NULLs and equal ones are dropped. A set, on a column with no other points,
/// counts as a range of both bounds and ends the walk; the 64 does not count it. `None`
/// if it takes nothing.
fn shape(
    index: &Index,
    columns: &[Column],
    templates: &[Option<Template>],
    collations: &Collations,
) -> Option<Shape> {
    let mut shape = Shape {
        taken: Vec::new(),
        points: 0,
        lower: false,
        upper: false,
        answered: Vec::new(),
        ranges: 1,
        set: false,
        columns: 0,
    };
    let at = positions(index, columns);
    // The columns a key holds past the points.
    let mut past = 0;
    // Whether a point taken may drop out of the walk when the read opens: then nothing after
    // it leaves the filter (`docs/sql-new-reads-plan.md`, section 5).
    let mut dropped = false;
    for (j, &c) in at.iter().enumerate() {
        let Some(c) = c else {
            break;
        };
        let on_column = || {
            (templates.iter().enumerate())
                .filter_map(move |(i, t)| t.as_ref().filter(|t| t.column == c).map(|t| (i, t)))
        };
        if let Some((i, t)) = on_column().find(|(_, t)| t.gives_points()) {
            let count = match &t.form {
                Form::Gives(Gives::Points(points)) => {
                    let order = |a: &Value, b: &Value| {
                        collations
                            .compare(own_collation(&columns[c]), a, b)
                            .expect("values of the column's type, in a collation the handle has")
                    };
                    let mut points = points.clone();
                    points.sort_by(order);
                    points.dedup_by(|a, b| order(a, b) == Ordering::Equal);
                    points.len()
                }
                Form::In(values) => values.len(),
                _ => 1,
            };
            if shape.ranges * count > MAX_RANGES {
                break;
            }
            shape.ranges *= count;
            shape.points += 1;
            shape.taken.push(i);
            if t.leaves && !dropped {
                shape.answered.push(i);
            }
            dropped |= t.may_drop();
            continue;
        }
        // A set, or a row set that holds the column.
        let set = (templates.iter().enumerate())
            .find(|(_, t)| t.as_ref().is_some_and(|t| t.is_set_of(c)));
        if let Some((i, t)) = set {
            shape.lower = true;
            shape.upper = true;
            shape.set = true;
            shape.taken.push(i);
            // A row set's complete rows are points of the run of the index's columns from
            // here that are the row's (`ranges_for`).
            past = match &t.as_ref().expect("a set's template").form {
                Form::RowSet { columns: row, .. } => run_of(&at, j, row).len(),
                _ => 1,
            };
            break;
        }
        // A row bound's run: its first column and the index's next ones, as far as they are
        // the row's next.
        let run = |row: &RowBound| {
            1 + (row.rest.iter().zip(&at[j + 1..]))
                .take_while(|(r, c)| Some(**r) == **c)
                .count()
        };
        // Its key cut to the run, as the walk's `row_place` cuts it.
        let width = |row: &RowBound| run(row).min(row.key.len());
        for (i, t) in on_column() {
            let (lower, upper) = t.bounds();
            // Row points are not taken here: they stay in the filter.
            if !lower && !upper {
                continue;
            }
            shape.lower |= lower;
            shape.upper |= upper;
            shape.taken.push(i);
            let (key, whole) = match &t.form {
                Form::Gives(Gives::Row(row)) => (width(row), row.key.len() <= run(row)),
                Form::Gives(Gives::RowBetween(both)) => {
                    let [lower, upper] = &**both;
                    (width(lower).max(width(upper)), false)
                }
                _ => (1, true),
            };
            past = past.max(key);
            // A row bound leaves only where the index's next columns take its whole key.
            if t.leaves && whole && !dropped {
                shape.answered.push(i);
            }
        }
        break;
    }
    shape.columns = shape.points + past;
    shape.answered.sort_unstable();
    let took = shape.points > 0 || shape.lower || shape.upper;
    took.then_some(shape)
}

/// The best index of a later table for a lookup (section 9): among the indexes the
/// handle can open, one whose walk takes a value of an outer column before one that takes
/// none, then by the rank of [`pick_at`], over the table's own and joining conjuncts
/// together; the first of equal ones.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) struct Looked {
    /// The index's stored name.
    pub(in crate::sql) index: String,
    /// The templates its walk takes, in the order written.
    pub(in crate::sql) templates: Vec<Template>,
    /// The positions among the conjuncts of those that leave the filter.
    pub(in crate::sql) answered: Vec<usize>,
    /// Whether a value is an outer column, so that the ranges are made for each outer row.
    pub(in crate::sql) outer: bool,
    /// A unique index with points on every column: a range gives one row at most.
    pub(in crate::sql) unique: bool,
    /// The most ranges, a set's not counted.
    pub(in crate::sql) ranges: usize,
    /// The columns of the key its searches compare: its columns with points, then a set's
    /// one column, a row set's run, or the most of its bounds' keys
    /// (`docs/sql-heuristics-plan.md`, section 5).
    pub(in crate::sql) columns: usize,
    /// Whether it reads a set's points.
    pub(in crate::sql) set: bool,
    /// What its ranges hold to points, as [`Reach::pointed`] has it, the places among
    /// the conjuncts it was looked at over: none with a set.
    pub(in crate::sql) pointed: Option<Pointed>,
    /// The positions among the conjuncts of those the estimate weighs its rows by: those that
    /// leave the filter, and those of values known from the outer row it takes, which stay
    /// (`docs/sql-new-reads-plan.md`, section 5).
    pub(in crate::sql) weighed: Vec<usize>,
}

/// The columns of the key the searches of `ranges` compare (`docs/sql-heuristics-plan.md`,
/// section 5): the most of any bounded end's key.
pub(in crate::sql) fn key_columns(ranges: &[Range]) -> usize {
    let width = |end: &std::ops::Bound<Vec<Value>>| match end {
        std::ops::Bound::Included(key) | std::ops::Bound::Excluded(key) => key.len(),
        std::ops::Bound::Unbounded => 0,
    };
    (ranges.iter())
        .map(|r| width(&r.from).max(width(&r.to)))
        .max()
        .unwrap_or(0)
}

/// How a read of `index` of `table` gives every column of `named` (their places in the table)
/// with no row read (`docs/sql-new-reads-plan.md`, section 14), `None` where it does not: each
/// a column of the index's first ones that every range of `ranges` holds to one value of the
/// column's type (or NULL), its value the range's, of a type whose equal values are the same
/// (not TEXT, or TEXT in `binary`); or the index's first column where its entries give its
/// value (`Table::entry_value`). `ranges` of `None` are a made read's, made when it opens: its
/// first column alone. No range reads nothing, alone.
pub(in crate::sql) fn alone(
    table: &Table,
    index: &str,
    ranges: Option<&[Range]>,
    named: &[usize],
) -> Option<super::Alone> {
    let ix = table.indexes().find(|ix| ix.name() == index)?;
    let columns = table.columns();
    let places: Vec<usize> = (ix.columns().iter())
        .map(|name| columns.iter().position(|c| c.name() == name.as_str()))
        .collect::<Option<_>>()?;
    let exact = |p: usize| {
        let column = &columns[p];
        column.ty() != Type::Text || own_collation(column) == Some("binary")
    };
    let key = |end: &Edge<Vec<Value>>| match end {
        Edge::Included(key) | Edge::Excluded(key) => Some(key.clone()),
        Edge::Unbounded => None,
    };
    // How many of the index's first columns every range holds to one value.
    let held = |i: usize| {
        let p = places[i];
        exact(p)
            && (ranges.unwrap_or(&[]).iter()).all(|range| {
                match (key(&range.from), key(&range.to)) {
                    (Some(from), Some(to)) => {
                        from.len() > i
                            && to.len() > i
                            && from[i] == to[i]
                            && (from[i].is_null() || from[i].type_of() == Some(columns[p].ty()))
                    }
                    _ => false,
                }
            })
    };
    let fixed_all = match ranges {
        Some(_) => (0..places.len()).take_while(|&i| held(i)).count(),
        None => 0,
    };
    let entry = table.entry_value(index);
    let mut fixed = 0;
    let mut first = false;
    for &p in named {
        match places.iter().position(|&q| q == p) {
            Some(i) if i < fixed_all => fixed = fixed.max(i + 1),
            Some(0) if entry => first = true,
            _ => return None,
        }
    }
    let first = first && fixed == 0;
    let places = places[..fixed.max(1).min(places.len())].to_vec();
    Some(super::Alone {
        index: index.to_string(),
        first,
        fixed,
        places,
    })
}

/// The share of the slots of a read `alone` of `table` whose rows are read all the same
/// (`docs/sql-new-reads-plan.md`, section 14): where its first column is taken from the entries
/// and is INTEGER or REAL and may be NULL, a NULL's, one value's share of the column's `values`
/// (a prefix of all zeros gives no value); none otherwise.
pub(in crate::sql) fn read_alone_rows(table: &Table, alone: &super::Alone, values: f64) -> f64 {
    let column = &table.columns()[alone.places[0]];
    let zeros = matches!(column.ty(), Type::Integer | Type::Real) && column.is_nullable();
    match alone.first && zeros {
        true => 1.0 / values.max(1.0),
        false => 0.0,
    }
}

/// The index a lookup of `table`, whose columns start at `start` in the joined row,
/// would read over `conjuncts`, those at its place in the loops; `None` if no index takes
/// anything. An index that takes an outer column's value comes before one that takes
/// constants alone, whatever their ranks: only the first is a lookup, and a point of a
/// constant on another index (`ON t.x = u.x AND t.flag`) must not hide it. Which of the
/// lookup and the held read through the other index is made, the estimate says. Where
/// `take` names an index, it is that index, where it too takes an outer value
/// (`docs/sql-ordered-reads-plan.md`, section 7: a chain names the index that holds its
/// keys), else the best.
pub(in crate::sql) fn look_up(
    table: &Table,
    start: usize,
    collations: &Collations,
    conjuncts: &[&Bound],
    take: Option<&str>,
    values: bool,
) -> Option<Looked> {
    let columns = table.columns();
    let templates: Vec<Option<Template>> = (conjuncts.iter().enumerate())
        .map(|(i, c)| template(c, start, columns, collations, values.then_some(i)))
        .collect();
    if let Some(name) = take
        && let Some(named) = best(table, columns, &templates, collations, true, Some(name))
        && named.outer
    {
        return Some(named);
    }
    best(table, columns, &templates, collations, true, None)
}

/// The best index of `table` over `templates`, by the rank of [`pick_at`]; with
/// `outer_first`, one whose walk takes a template with an outer column before any that
/// takes none; the first of equal ones; only the index named `only` where given.
fn best(
    table: &Table,
    columns: &[Column],
    templates: &[Option<Template>],
    collations: &Collations,
    outer_first: bool,
    only: Option<&str>,
) -> Option<Looked> {
    let has_outer = |i: &usize| templates[*i].as_ref().is_some_and(Template::has_outer);
    let mut best: Option<((bool, Rank), &Index, Shape)> = None;
    for index in table.indexes() {
        if !can_open(index, columns, collations) || only.is_some_and(|name| index.name() != name) {
            continue;
        }
        let Some(shape) = shape(index, columns, templates, collations) else {
            continue;
        };
        let width = index.columns().len();
        let rank = Rank {
            unique_whole: index.is_unique() && shape.points == width,
            points: shape.points,
            range: u8::from(shape.lower) + u8::from(shape.upper),
            narrow: Reverse(width),
        };
        let rank = (outer_first && shape.taken.iter().any(has_outer), rank);
        if best.as_ref().is_none_or(|(b, ..)| rank > *b) {
            best = Some((rank, index, shape));
        }
    }
    let ((_, rank), index, shape) = best?;
    let templates_in = templates;
    let mut taken = shape.taken.clone();
    taken.sort_unstable();
    let templates: Vec<Template> = taken
        .iter()
        .map(|&i| templates_in[i].clone().expect("a template taken"))
        .collect();
    // The walk takes the points of each first column first, one template each.
    let pointed = (shape.points > 0 && !shape.set).then(|| {
        let mut answered = shape.taken[..shape.points].to_vec();
        answered.sort_unstable();
        Pointed {
            index: index.name().to_string(),
            columns: shape.points,
            answered,
        }
    });
    let mut weighed: Vec<usize> = (taken.iter().copied())
        .filter(|&i| {
            shape.answered.contains(&i)
                || templates_in[i]
                    .as_ref()
                    .is_some_and(|t| t.is_known() && !t.is_set_of(t.column))
        })
        .collect();
    weighed.sort_unstable();
    Some(Looked {
        index: index.name().to_string(),
        outer: templates.iter().any(Template::has_outer),
        templates,
        weighed,
        answered: shape.answered,
        unique: rank.unique_whole,
        ranges: shape.ranges,
        columns: shape.columns,
        set: shape.set,
        pointed,
    })
}

/// What a read whose ranges are made when it opens reads: nothing, every row, or ranges.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) enum Made {
    /// A value makes a conjunct that is never TRUE: a NULL in a comparison or a
    /// `BETWEEN`, a quantified comparison's `ANY` of no value or `ALL` over a NULL.
    Nothing,
    /// Every row: a set whose points cost more than a scan, or a quantified
    /// comparison's `ALL` over no rows, and no other range.
    Scan,
    Ranges(Vec<Range>),
}

/// What a template gives once its values are in.
enum Instance {
    /// A usable conjunct.
    Usable(Usable),
    /// A conjunct that is never TRUE: the read reads nothing.
    Never,
    /// A conjunct that is TRUE for every row, a NULL in its column too: no bound from it
    /// (`docs/sql-quantified-plan.md`, section 7, an `ALL` over no rows).
    Always,
}

/// What a search of a set's points costs, for the rule of the set
/// (`docs/sql-heuristics-plan.md`, section 5): by what it reads and the table's `length`,
/// as the length is when the read opens, where the plan priced it; else [`SEARCH`].
fn set_search(search: Option<choose::Searched>, length: f64) -> f64 {
    match search {
        Some(searched) => choose::searched(searched, length),
        None => SEARCH,
    }
}

/// What a search of a set's or a row set's points reads, put in each such template of
/// `templates`, a read of `index` of `table` (`docs/sql-heuristics-plan.md`, section 5):
/// the key's columns those [`ranges_for`] searches, the points before the set and the
/// set's column, or a row set's run of the index's columns from there, `rows_a_value` the
/// rows of a value of the index's first column. The planner calls it where the section is
/// on.
pub(in crate::sql) fn price_sets(
    templates: &mut [Template],
    table: &Table,
    index: &str,
    rows_a_value: f64,
) {
    let Some(ix) = table.indexes().find(|ix| ix.name() == index) else {
        return;
    };
    let at = positions(ix, table.columns());
    // The points before a set: each first column of the index a template gives points on,
    // as `shape` takes them.
    let before = (at.iter())
        .take_while(|c| {
            c.is_some_and(|c| (templates.iter()).any(|t| t.column == c && t.gives_points()))
        })
        .count();
    for t in templates.iter_mut() {
        let width = match &t.form {
            Form::Set { .. } => (at.iter().position(|&c| c == Some(t.column))).map(|p| p + 1),
            Form::RowSet { columns: row, .. } => {
                let run = run_of(&at, before, row).len();
                (run > 0).then_some(before + run)
            }
            _ => None,
        };
        if let Some(width) = width {
            t.search = table
                .search_reads(index, width)
                .map(|reads| (reads, rows_a_value));
        }
    }
}

/// The ranges of `index`, of a table of `columns`, that `templates` (a [`Looked`]'s or a
/// made read's) make when the read opens: with the values of `row`, the joined row, for
/// an outer column; of `env` for a captured value; a scalar subquery's and a set run
/// through `env` if they have not been. A set's points are read where `n * SEARCH`, `n`
/// the ranges in all, is below the table's `length` (`docs/sql-subqueries-plan.md`,
/// section 8), which is read only then; else its column is left out.
pub(in crate::sql) fn ranges_for(
    index: &Index,
    columns: &[Column],
    templates: &[Template],
    row: &[Value],
    env: &Env<'_>,
    length: &mut dyn FnMut() -> Result<u64, Error>,
    known: &[Option<Value>],
) -> Result<Made, Error> {
    let mut usable = Vec::with_capacity(templates.len());
    let mut set = None;
    let mut row_set = None;
    for (i, t) in templates.iter().enumerate() {
        if let Form::Set { subquery, by } = &t.form {
            set = Some((t.column, subquery, by, t.search));
            continue;
        }
        if let Form::RowSet {
            columns: set_columns,
            subquery,
            by,
        } = &t.form
        {
            row_set = Some((set_columns, subquery, by, t.search));
            continue;
        }
        // A conjunct TRUE for every row is left out of the walk, as one no index answers.
        let known = known.get(i).and_then(Option::as_ref);
        match instantiate(t, &columns[t.column], row, env, known)? {
            Instance::Usable(u) => usable.push(Some(u)),
            Instance::Never => return Ok(Made::Nothing),
            Instance::Always => usable.push(None),
        }
    }
    let collations = env.collations;
    let mut walk = walk(index, columns, &usable, collations);
    if let Some((c, subquery, by, search)) = set {
        let column = &columns[c];
        let at = (index.columns().iter())
            .position(|name| name == column.name())
            .expect("a set's column is the index's");
        // The set's column is the one after the points the walk took, which reads no
        // bound on it.
        let before = walk.as_ref().map_or(0, |w| w.points.len());
        let open = walk
            .as_ref()
            .is_none_or(|w| w.lower.is_none() && w.upper.is_none());
        if at == before && open {
            let values = env.subqueries.set(subquery, by, row, env).map_err(|e| *e)?;
            let order = |a: &Value, b: &Value| {
                collations
                    .compare(own_collation(column), a, b)
                    .expect("values of the column's type, in a collation the handle has")
            };
            let mut points: Vec<Value> = (values.values().iter())
                .filter_map(|k| match cut(column, k, by) {
                    Some(Cut::At(v)) => Some(v),
                    _ => None,
                })
                .collect();
            points.sort_by(order);
            points.dedup_by(|a, b| order(a, b) == Ordering::Equal);
            let ranges = (walk.as_ref().map_or(1, Walk::ranges_count)).saturating_mul(points.len());
            let length = length()? as f64;
            if (ranges as f64) * set_search(search, length) < length {
                let walk = walk.get_or_insert_with(Walk::empty);
                walk.points.push(points);
            }
        }
    }
    // A row set (`docs/sql-row-values-plan.md`, section 7): its complete rows as points
    // of several columns on the run of the index's columns, after the walk's points,
    // that are the row's; read by the rule of the set, and else left out.
    if let Some((set_columns, subquery, by, search)) = row_set {
        let before = walk.as_ref().map_or(0, |w| w.points.len());
        let open = walk
            .as_ref()
            .is_none_or(|w| w.lower.is_none() && w.upper.is_none());
        let at = positions(index, columns);
        let run = run_of(&at, before, set_columns);
        if open && !run.is_empty() {
            let set = (env.subqueries)
                .row_set(subquery, by, row, env)
                .map_err(|e| *e)?;
            // A row with a constant that is no value of its column's type equals none.
            let cut_rows = set.complete().iter().filter_map(|r| {
                (set_columns.iter().zip(r).zip(by.iter()))
                    .map(|((&c, k), by)| match cut(&columns[c], k, by) {
                        Some(Cut::At(v)) => Some(v),
                        _ => None,
                    })
                    .collect::<Option<Vec<Value>>>()
            });
            let keys = on_run(cut_rows, &run, &at, before, columns, collations);
            let ranges = (walk.as_ref().map_or(1, Walk::ranges_count)).saturating_mul(keys.len());
            let length = length()? as f64;
            if (ranges as f64) * set_search(search, length) < length {
                let order = |k: usize, a: &Value, b: &Value| {
                    let column = &columns[at[before + k].expect("a run's column is the index's")];
                    collations
                        .compare(own_collation(column), a, b)
                        .expect("values of the column's type, in a collation the handle has")
                };
                let walk = walk.get_or_insert_with(Walk::empty);
                walk.push_joint(keys, run.len(), order);
            }
        }
    }
    Ok(match walk {
        Some(walk) => Made::Ranges(ranges(&walk)),
        None => Made::Scan,
    })
}

/// The values known from the outer row of `templates`, a lookup's, for `row`, the joined row
/// in hand (`docs/sql-new-reads-plan.md`, section 5), evaluated in `env` before its ranges are
/// made, each from `joining`, the step's, or the template itself: one a template, `None` for
/// a template with none, and for one whose value fails, which leaves no bound. A value that
/// cannot fail, whose conjunct left the filter, raises what it raises, and so does any value an
/// error of the store or the transaction stops (`Error::Db`, a correlated subquery's read): no
/// value that fails, which its conjunct would raise again only where a row reaches it.
pub(in crate::sql) fn known_values(
    templates: &[Template],
    row: &[Value],
    env: &Env<'_>,
    joining: Option<&Bound>,
) -> Result<Vec<Option<Value>>, Error> {
    let mut values = Vec::with_capacity(templates.len());
    for t in templates {
        let (Form::Value {
            value: Operand::Known(known),
            ..
        }
        | Form::Stem {
            pattern: Operand::Known(known),
            ..
        }) = &t.form
        else {
            values.push(None);
            continue;
        };
        let bound = known.bound(joining);
        match crate::sql::expr::eval::eval(bound, row, env) {
            Ok(value) => values.push(Some(value.into_owned())),
            Err(e) if !t.leaves && !matches!(*e, Error::Db(_)) => values.push(None),
            Err(e) => return Err(*e),
        }
    }
    Ok(values)
}

/// `t` with the values put in, of `row` for an outer column and of `env` for the others:
/// what it gives, as [`usable`] would for the same conjunct with those values as
/// constants. Never TRUE for a NULL in a comparison or a `BETWEEN`. A quantified
/// comparison's bound comes from its edges (`docs/sql-quantified-plan.md`, section 7):
/// never TRUE for an `ANY` of no value or an `ALL` over a NULL, TRUE for every row for an
/// `ALL` over no rows. A set is not given here.
fn instantiate(
    t: &Template,
    column: &Column,
    row: &[Value],
    env: &Env<'_>,
    known_value: Option<&Value>,
) -> Result<Instance, Error> {
    let value = |operand: &Operand| -> Result<Value, Error> {
        Ok(match operand {
            Operand::Const(k) => k.clone(),
            Operand::Outer(p) => row[*p].clone(),
            Operand::Captured(k) => env.outer[*k].clone(),
            Operand::Scalar(subquery) => {
                env.subqueries.scalar(subquery, row, env).map_err(|e| *e)?
            }
            Operand::Known(_) => unreachable!("a known value evaluated before"),
        })
    };
    // A value known from the outer row, evaluated by [`known_values`]: where it failed, no
    // bound from it, its conjunct, left in the filter, failing where a row reaches it
    // (`docs/sql-new-reads-plan.md`, section 5).
    let known = |operand: &Operand| -> Result<Option<Value>, Error> {
        match operand {
            Operand::Known(_) => Ok(known_value.cloned()),
            _ => value(operand).map(Some),
        }
    };
    let compared =
        |op: CompareOp, k: &Value, by: &By| cut(column, k, by).and_then(|c| gives(op, c));
    let gives = match &t.form {
        Form::Gives(gives) => gives.clone(),
        Form::Compare { op, value: p, by } => match compared(*op, &row[*p], by) {
            Some(gives) => gives,
            None => return Ok(Instance::Never),
        },
        Form::Value { op, value: v, by } => {
            let Some(v) = known(v)? else {
                return Ok(Instance::Always);
            };
            match compared(*op, &v, by) {
                Some(gives) => gives,
                None => return Ok(Instance::Never),
            }
        }
        Form::Stem {
            pattern,
            escape,
            collation,
        } => {
            let pattern = match known(pattern)? {
                None => return Ok(Instance::Always),
                Some(Value::Null) => return Ok(Instance::Never),
                Some(Value::Text(pattern)) => pattern,
                Some(_) => return Ok(Instance::Always),
            };
            let Ok(parts) = crate::sql::expr::like::read(&pattern, escape.as_deref()) else {
                return Ok(Instance::Always);
            };
            let stem = stem(&parts);
            if stem.is_empty() {
                return Ok(Instance::Always);
            }
            let lower = Limit::included(Value::text(stem.as_str()));
            match env.collations.stem_end(collation, &stem) {
                Some(Some(end)) => Gives::Both(lower, Limit::excluded(Value::text(end))),
                Some(None) => Gives::Lower(lower),
                None => return Ok(Instance::Always),
            }
        }
        Form::Between { low, high, by } => {
            let (low, high) = (value(low)?, value(high)?);
            let (Some(lower), Some(upper)) = (
                compared(CompareOp::GtEq, &low, &by[0]),
                compared(CompareOp::LtEq, &high, &by[1]),
            ) else {
                return Ok(Instance::Never);
            };
            let (Gives::Lower(lower), Gives::Upper(upper)) = (lower, upper) else {
                unreachable!("`>=` gives a lower bound and `<=` an upper one");
            };
            Gives::Both(lower, upper)
        }
        Form::In(list) => {
            let mut points = Vec::new();
            for (operand, by) in list {
                let k = value(operand)?;
                if k.is_null() {
                    continue;
                }
                if let Some(Cut::At(v)) = cut(column, &k, by) {
                    points.push(v);
                }
            }
            Gives::Points(points)
        }
        Form::Quantified {
            subquery,
            op,
            all,
            by,
        } => {
            let edges = (env.subqueries)
                .edges(subquery, by, row, env)
                .map_err(|e| *e)?;
            // Over no rows `ANY` is TRUE for no row and `ALL` for every row; with a NULL
            // among the values `ALL` is TRUE for none, and so is `ANY` of NULLs alone.
            if !edges.rows() {
                return Ok(if *all {
                    Instance::Always
                } else {
                    Instance::Never
                });
            }
            if *all && edges.null() {
                return Ok(Instance::Never);
            }
            let Some((least, greatest)) = edges.ends() else {
                return Ok(Instance::Never);
            };
            // `ANY` is TRUE from the least up or to the greatest; `ALL` above the greatest
            // or below the least.
            let edge = match (op, all) {
                (CompareOp::Gt | CompareOp::GtEq, false)
                | (CompareOp::Lt | CompareOp::LtEq, true) => least,
                _ => greatest,
            };
            match compared(*op, edge, by) {
                Some(gives) => gives,
                None => return Ok(Instance::Never),
            }
        }
        Form::Set { .. } | Form::RowSet { .. } => {
            unreachable!("a set's points are put in by `ranges_for`")
        }
    };
    Ok(Instance::Usable(Usable {
        column: t.column,
        gives,
        leaves: t.leaves,
    }))
}
