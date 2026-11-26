//! Index picking (`docs/index-picking-plan.md`): the conjuncts of a query's `WHERE` that
//! an index of the table answers become ranges of `tables::Tx::index_range`.
//!
//! - **A usable conjunct** (section 3) compares one column of the table with a
//!   constant that is not NULL, in the order the column's index keeps: `=`, `<`, `<=`,
//!   `>`, `>=` (a constant on either side), `BETWEEN`, `IN`, `IS NULL`, `IS NOT NULL`;
//!   or is a `LIKE` of a column whose pattern was read when the plan was made and has a
//!   stem, in the column's own collation, which has an end function
//!   (`docs/sql-functions-plan.md`, section 10). Recognising one is one `match` on the
//!   conjunct and its operands' nodes: nothing recurses.
//! - **A `LIKE` stays in the filter.** Its stem's range holds every row the pattern
//!   matches and may hold others, so it gives bounds and is not answered; every other
//!   usable conjunct the walk takes leaves the filter.
//! - **A constant's cut** (section 5) is its place in the order of the column's type,
//!   so that an INTEGER column compared with a REAL, and the reverse, gives bounds as a
//!   constant of the column's own type does.
//! - **An index's walk** (section 4) takes points on its first columns, then at most
//!   one range on the next; each combination of points is one range, and the ranges
//!   never overlap and are in the index's order.
//! - **The pick** (section 6): of the indexes the handle can open whose walk took
//!   something, the best by a rule that reads the table's handle alone; the conjuncts
//!   its ranges answer leave the filter, and the rest stay in the order written.
//! - **A made read** (`docs/sql-subqueries-plan.md`, section 8): a value known only when
//!   the read opens, a captured value, an uncorrelated scalar subquery's or an
//!   uncorrelated `IN`'s set, is a template's, and the ranges are made when the read
//!   opens. A set gives points that are read only where they cost less than a scan, and
//!   stays in the filter.

use std::cmp::{Ordering, Reverse};
use std::ops::Bound as Edge;

use sqlparse::ast::LogicalOp;

use super::choose::SEARCH;
use super::{Access, Ids, Range};
use crate::model::tables::{Collations, Column, DEFAULT_COLLATION, Index, Table, Type, Value};
use crate::sql::Error;
use crate::sql::expr::eval::{Env, integer_against_real};
use crate::sql::expr::like::{Pattern, stem};
use crate::sql::expr::{Bound, By, CompareOp, Subquery};

/// What [`pick`] chose: how the rows are read, the filter left for them, and, for an
/// index, the positions among its columns that every range holds to one point
/// (`docs/sql-order-limit-plan.md`, section 8), in the index's order.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) struct Picked {
    pub(in crate::sql) access: Access,
    pub(in crate::sql) filter: Option<Bound>,
    pub(in crate::sql) fixed: Vec<usize>,
}

/// How a query on `table` reads its rows, and the filter left for them (section 6):
/// the best index by the rule, with the conjuncts its ranges answer taken out of
/// `filter`; or, if no index the handle can open takes anything, the scan with the
/// whole filter. It reads the table's handle and the handle's collations, nothing else.
pub(in crate::sql) fn pick(table: &Table, collations: &Collations, filter: Bound) -> Picked {
    pick_at(table, 0, collations, filter)
}

/// [`pick`] for a table whose columns start at `start` in the row the filter reads: a
/// join's (`docs/sql-joins-plan.md`, section 7), whose filter is over the joined row and
/// reads this table alone.
pub(in crate::sql) fn pick_at(
    table: &Table,
    start: usize,
    collations: &Collations,
    filter: Bound,
) -> Picked {
    if let Some(made) = made_pick(table, start, collations, &filter) {
        return made;
    }
    let columns = table.columns();
    let best = {
        let written: Vec<&Bound> = match &filter {
            Bound::Logical {
                op: LogicalOp::And,
                operands,
            } => operands.iter().collect(),
            other => vec![other],
        };
        let usable: Vec<Option<Usable>> = written
            .iter()
            .map(|c| usable_at(c, start, columns, collations))
            .collect();
        let mut best: Option<(Rank, &Index, Walk)> = None;
        for index in table.indexes() {
            if !can_open(index, columns, collations) {
                continue;
            }
            let Some(walk) = walk(index, columns, &usable, collations) else {
                continue;
            };
            let rank = Rank::of(index, &walk);
            // The first of equal ones, in the order of `Table::indexes()`.
            if best.as_ref().is_none_or(|(b, ..)| rank > *b) {
                best = Some((rank, index, walk));
            }
        }
        best.map(|(_, index, walk)| (index.name().to_string(), walk))
    };
    let Some((index, walk)) = best else {
        return Picked {
            access: Access::Scan,
            filter: Some(filter),
            fixed: Vec::new(),
        };
    };
    let fixed = (walk.points.iter().enumerate())
        .filter(|(_, points)| points.len() == 1)
        .map(|(i, _)| i)
        .collect();
    let ranges = ranges(&walk);
    let mut residual: Vec<Bound> = conjuncts(filter)
        .into_iter()
        .enumerate()
        .filter(|(i, _)| !walk.answered.contains(i))
        .map(|(_, conjunct)| conjunct)
        .collect();
    let filter = match residual.len() {
        0 => None,
        1 => residual.pop(),
        _ => Some(Bound::Logical {
            op: LogicalOp::And,
            operands: residual,
        }),
    };
    // What a tail needs of the ids is settled after the pick, by `plan/order.rs`.
    let ids = Ids::Any;
    Picked {
        access: Access::Index { index, ranges, ids },
        filter,
        fixed,
    }
}

/// The pick of a made read (`docs/sql-subqueries-plan.md`, section 8), if the best index
/// over `filter`'s conjuncts takes a value known only when the read opens: the index by
/// the rank of [`look_up`] over the conjuncts' templates, a set counted as a range of both
/// bounds; its conjuncts that leave the filter taken out, a set's kept. `None` where no
/// conjunct waits for the read, or the best index takes none that does: the pick of
/// today, by constants alone.
fn made_pick(
    table: &Table,
    start: usize,
    collations: &Collations,
    filter: &Bound,
) -> Option<Picked> {
    let written: Vec<&Bound> = match filter {
        Bound::Logical {
            op: LogicalOp::And,
            operands,
        } => operands.iter().collect(),
        other => vec![other],
    };
    let columns = table.columns();
    // A value of another source's column has no place in a read of this table alone.
    let templates: Vec<Option<Template>> = (written.iter())
        .map(|c| template(c, start, columns, collations).filter(|t| !t.has_outer()))
        .collect();
    if !templates.iter().flatten().any(Template::waits) {
        return None;
    }
    let looked = best(table, columns, &templates, collations)?;
    if !looked.templates.iter().any(Template::waits) {
        return None;
    }
    let residual: Vec<Bound> = (written.into_iter().enumerate())
        .filter(|(i, _)| !looked.answered.contains(i))
        .map(|(_, conjunct)| conjunct.clone())
        .collect();
    Some(Picked {
        access: Access::Made {
            index: looked.index,
            values: looked.templates,
            ids: Ids::Any,
        },
        filter: super::join::and(residual),
        fixed: Vec::new(),
    })
}

/// The conjuncts of a bound `WHERE`: the operands of its top `AND`, or the whole of it.
/// The parser merges nested `AND`s into one, so no conjunct is an `AND`.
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
            for (element, by) in list {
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
    /// The positions of the conjuncts the ranges answer, which leave the filter, in
    /// the order written: a `LIKE` that gives a bound is not among them.
    pub(in crate::sql) answered: Vec<usize>,
}

impl Walk {
    /// Whether it took anything: points, or a bound.
    pub(in crate::sql) fn took(&self) -> bool {
        !self.points.is_empty() || self.lower.is_some() || self.upper.is_some()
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
    let mut walk = Walk {
        points: Vec::new(),
        lower: None,
        upper: None,
        answered: Vec::new(),
    };
    let mut ranges = 1;
    for name in index.columns() {
        // `tables` refuses to drop a column an index names.
        let Some(c) = columns.iter().position(|column| column.name() == name) else {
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
        // The first conjunct written that gives points.
        if let Some((
            i,
            Usable {
                gives: Gives::Points(points),
                ..
            },
        )) = on_column().find(|(_, u)| matches!(u.gives, Gives::Points(_)))
        {
            let mut points = points.clone();
            points.sort_by(order);
            points.dedup_by(|a, b| order(a, b) == Ordering::Equal);
            if ranges * points.len() > MAX_RANGES {
                break;
            }
            ranges *= points.len();
            walk.points.push(points);
            walk.answered.push(i);
            continue;
        }
        // The tightest bounds. Every bound on the column leaves the filter but a
        // `LIKE`'s: the ranges hold the tightest of each side exactly, and give no row
        // that is NULL in the column, so every looser bound, a `BETWEEN`'s included, is
        // TRUE for every row they give. A `LIKE`'s range may hold rows its pattern does
        // not match, so it stays (`docs/sql-functions-plan.md`, section 10).
        let mut lower: Option<&Limit> = None;
        let mut upper: Option<&Limit> = None;
        for (i, u) in on_column() {
            let (lo, hi) = match &u.gives {
                Gives::Lower(lo) => (Some(lo), None),
                Gives::Upper(hi) => (None, Some(hi)),
                Gives::Both(lo, hi) => (Some(lo), Some(hi)),
                Gives::Points(_) => unreachable!("the column has no points"),
            };
            if let Some(lo) = lo
                && lower.is_none_or(|cur| tighter(lo, cur, Ordering::Greater, order))
            {
                lower = Some(lo);
            }
            if let Some(hi) = hi
                && upper.is_none_or(|cur| tighter(hi, cur, Ordering::Less, order))
            {
                upper = Some(hi);
            }
            if u.leaves {
                walk.answered.push(i);
            }
        }
        walk.lower = lower.cloned();
        walk.upper = upper.cloned();
        break;
    }
    walk.answered.sort_unstable();
    walk.took().then_some(walk)
}

/// Whether `new` is a tighter bound than `cur`: further in the direction `inward`
/// (`Greater` for a lower bound, `Less` for an upper one), or equal and excluded where
/// `cur` is included.
fn tighter(
    new: &Limit,
    cur: &Limit,
    inward: Ordering,
    order: impl Fn(&Value, &Value) -> Ordering,
) -> bool {
    match order(&new.value, &cur.value) {
        Ordering::Equal => !new.included && cur.included,
        o => o == inward,
    }
}

/// The ranges of a walk (section 4's table): one for each combination of points, in
/// the index's order.
pub(in crate::sql) fn ranges(walk: &Walk) -> Vec<Range> {
    let mut keys: Vec<Vec<Value>> = vec![Vec::new()];
    for points in &walk.points {
        keys = keys
            .iter()
            .flat_map(|key| points.iter().map(move |p| with(key, p)))
            .collect();
    }
    keys.into_iter()
        .map(|p| {
            let from = match (&walk.lower, &walk.upper) {
                (Some(lo), _) => edge(with(&p, &lo.value), lo.included),
                // No lower bound: after the NULLs, which no upper bound holds.
                (None, Some(_)) => Edge::Excluded(with(&p, &Value::Null)),
                (None, None) => Edge::Included(p.clone()),
            };
            let to = match &walk.upper {
                Some(hi) => edge(with(&p, &hi.value), hi.included),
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
}

impl Operand {
    /// Whether it is known only when the read opens.
    fn waits(&self) -> bool {
        matches!(self, Operand::Captured(_) | Operand::Scalar(_))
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
}

/// A usable conjunct of a later table (section 9): the position of its column among the
/// table's columns, what it gives there before the values are in, and whether it leaves
/// the filter when the walk takes it.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) struct Template {
    pub(in crate::sql) column: usize,
    pub(in crate::sql) form: Form,
    pub(in crate::sql) leaves: bool,
}

impl Template {
    /// Whether it reads the joined row: a value of it is an outer column, so that its
    /// ranges are made for each outer row.
    pub(in crate::sql) fn has_outer(&self) -> bool {
        let outer = |o: &Operand| matches!(o, Operand::Outer(_));
        match &self.form {
            Form::Gives(_) | Form::Value { .. } | Form::Set { .. } | Form::Quantified { .. } => {
                false
            }
            Form::Compare { .. } => true,
            Form::Between { low, high, .. } => outer(low) || outer(high),
            Form::In(list) => list.iter().any(|(o, _)| outer(o)),
        }
    }

    /// Whether a value of it is known only when the read opens: a captured value, an
    /// uncorrelated subquery's value or set (`docs/sql-subqueries-plan.md`, section 8).
    pub(in crate::sql) fn waits(&self) -> bool {
        match &self.form {
            Form::Gives(_) | Form::Compare { .. } => false,
            Form::Value { .. } | Form::Set { .. } | Form::Quantified { .. } => true,
            Form::Between { low, high, .. } => low.waits() || high.waits(),
            Form::In(list) => list.iter().any(|(o, _)| o.waits()),
        }
    }

    /// Whether it is an `IN`'s set.
    fn is_set(&self) -> bool {
        matches!(self.form, Form::Set { .. })
    }

    /// Whether it gives points, as `=` and `IN` do; a set is not counted so.
    fn gives_points(&self) -> bool {
        match &self.form {
            Form::Gives(gives) => matches!(gives, Gives::Points(_)),
            Form::Compare { op, .. } | Form::Value { op, .. } => *op == CompareOp::Eq,
            Form::Between { .. } | Form::Set { .. } | Form::Quantified { .. } => false,
            Form::In(_) => true,
        }
    }

    /// The bounds it gives, lower and upper, if it gives no points.
    fn bounds(&self) -> (bool, bool) {
        match &self.form {
            Form::Gives(Gives::Points(_)) | Form::In(_) => (false, false),
            Form::Gives(Gives::Lower(_)) => (true, false),
            Form::Gives(Gives::Upper(_)) => (false, true),
            Form::Gives(Gives::Both(..)) | Form::Between { .. } | Form::Set { .. } => (true, true),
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
) -> Option<Template> {
    if let Some(u) = usable_at(conjunct, start, columns, collations) {
        return Some(Template {
            column: u.column,
            form: Form::Gives(u.gives),
            leaves: u.leaves,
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
            let (c, op, other) = match (own(left, start, n), own(right, start, n)) {
                (Some(c), None) => (c, *op, &**right),
                (None, Some(c)) => (c, reversed(*op), &**left),
                _ => return None,
            };
            let by = by.clone();
            match operand(&columns[c], other, &by, start, n)? {
                Operand::Outer(value) => (c, Form::Compare { op, value, by }),
                Operand::Const(_) => return None,
                value => (c, Form::Value { op, value, by }),
            }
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
            for (element, by) in list {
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
            });
        }
        // `c op ANY (subquery)` or `c op ALL (subquery)` (`docs/sql-quantified-plan.md`,
        // section 7): its range holds exactly the rows it is TRUE for, so it leaves the
        // filter.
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
    };
    for name in index.columns() {
        let Some(c) = columns.iter().position(|column| column.name() == name) else {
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
            shape.answered.push(i);
            continue;
        }
        if let Some((i, _)) = on_column().find(|(_, t)| t.is_set()) {
            shape.lower = true;
            shape.upper = true;
            shape.set = true;
            shape.taken.push(i);
            break;
        }
        for (i, t) in on_column() {
            let (lower, upper) = t.bounds();
            shape.lower |= lower;
            shape.upper |= upper;
            shape.taken.push(i);
            if t.leaves {
                shape.answered.push(i);
            }
        }
        break;
    }
    shape.answered.sort_unstable();
    let took = shape.points > 0 || shape.lower || shape.upper;
    took.then_some(shape)
}

/// The best index of a later table for a lookup (section 9): among the indexes the
/// handle can open, by the rank of [`pick`], over the table's own and joining conjuncts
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
    /// Whether it reads a set's points.
    pub(in crate::sql) set: bool,
}

/// The index a lookup of `table`, whose columns start at `start` in the joined row,
/// would read over `conjuncts`, those at its place in the loops; `None` if no index takes
/// anything.
pub(in crate::sql) fn look_up(
    table: &Table,
    start: usize,
    collations: &Collations,
    conjuncts: &[&Bound],
) -> Option<Looked> {
    let columns = table.columns();
    let templates: Vec<Option<Template>> = conjuncts
        .iter()
        .map(|c| template(c, start, columns, collations))
        .collect();
    best(table, columns, &templates, collations)
}

/// The best index of `table` over `templates`, by the rank of [`pick`]; the first of
/// equal ones.
fn best(
    table: &Table,
    columns: &[Column],
    templates: &[Option<Template>],
    collations: &Collations,
) -> Option<Looked> {
    let mut best: Option<(Rank, &Index, Shape)> = None;
    for index in table.indexes() {
        if !can_open(index, columns, collations) {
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
        if best.as_ref().is_none_or(|(b, ..)| rank > *b) {
            best = Some((rank, index, shape));
        }
    }
    let (rank, index, shape) = best?;
    let mut taken = shape.taken.clone();
    taken.sort_unstable();
    let templates: Vec<Template> = taken
        .iter()
        .map(|&i| templates[i].clone().expect("a template taken"))
        .collect();
    Some(Looked {
        index: index.name().to_string(),
        outer: templates.iter().any(Template::has_outer),
        templates,
        answered: shape.answered,
        unique: rank.unique_whole,
        ranges: shape.ranges,
        set: shape.set,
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
) -> Result<Made, Error> {
    let mut usable = Vec::with_capacity(templates.len());
    let mut set = None;
    for t in templates {
        if let Form::Set { subquery, by } = &t.form {
            set = Some((t.column, subquery, by));
            continue;
        }
        // A conjunct TRUE for every row is left out of the walk, as one no index answers.
        match instantiate(t, &columns[t.column], row, env)? {
            Instance::Usable(u) => usable.push(Some(u)),
            Instance::Never => return Ok(Made::Nothing),
            Instance::Always => usable.push(None),
        }
    }
    let collations = env.collations;
    let mut walk = walk(index, columns, &usable, collations);
    if let Some((c, subquery, by)) = set {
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
            let ranges: usize = (walk.iter().flat_map(|w| &w.points))
                .map(Vec::len)
                .product::<usize>()
                .saturating_mul(points.len());
            if (ranges as f64) * SEARCH < length()? as f64 {
                let walk = walk.get_or_insert_with(|| Walk {
                    points: Vec::new(),
                    lower: None,
                    upper: None,
                    answered: Vec::new(),
                });
                walk.points.push(points);
            }
        }
    }
    Ok(match walk {
        Some(walk) => Made::Ranges(ranges(&walk)),
        None => Made::Scan,
    })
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
) -> Result<Instance, Error> {
    let value = |operand: &Operand| -> Result<Value, Error> {
        Ok(match operand {
            Operand::Const(k) => k.clone(),
            Operand::Outer(p) => row[*p].clone(),
            Operand::Captured(k) => env.outer[*k].clone(),
            Operand::Scalar(subquery) => {
                env.subqueries.scalar(subquery, row, env).map_err(|e| *e)?
            }
        })
    };
    let compared =
        |op: CompareOp, k: &Value, by: &By| cut(column, k, by).and_then(|c| gives(op, c));
    let gives = match &t.form {
        Form::Gives(gives) => gives.clone(),
        Form::Compare { op, value: p, by } => match compared(*op, &row[*p], by) {
            Some(gives) => gives,
            None => return Ok(Instance::Never),
        },
        Form::Value { op, value: v, by } => match compared(*op, &value(v)?, by) {
            Some(gives) => gives,
            None => return Ok(Instance::Never),
        },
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
        Form::Set { .. } => unreachable!("a set's points are put in by `ranges_for`"),
    };
    Ok(Instance::Usable(Usable {
        column: t.column,
        gives,
        leaves: t.leaves,
    }))
}
