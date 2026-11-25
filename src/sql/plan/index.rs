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

use std::cmp::{Ordering, Reverse};
use std::ops::Bound as Edge;

use sqlparse::ast::LogicalOp;

use super::{Access, Ids, Range};
use crate::model::tables::{Collations, Column, DEFAULT_COLLATION, Index, Table, Type, Value};
use crate::sql::expr::eval::integer_against_real;
use crate::sql::expr::like::{Pattern, stem};
use crate::sql::expr::{Bound, By, CompareOp};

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
            .map(|c| usable(c, columns, collations))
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
pub(in crate::sql) fn usable(
    conjunct: &Bound,
    columns: &[Column],
    collations: &Collations,
) -> Option<Usable> {
    let (column, gives) = match conjunct {
        Bound::Compare {
            op,
            left,
            right,
            by,
            ..
        } => match (&**left, &**right) {
            (Bound::Column(c), Bound::Const(k)) => (*c, gives(*op, cut(&columns[*c], k, by)?)?),
            (Bound::Const(k), Bound::Column(c)) => {
                (*c, gives(reversed(*op), cut(&columns[*c], k, by)?)?)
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
            let (Bound::Column(c), Bound::Const(lo), Bound::Const(hi)) =
                (&**operand, &**low, &**high)
            else {
                return None;
            };
            let column = &columns[*c];
            let Some(Gives::Lower(lower)) = gives(CompareOp::GtEq, cut(column, lo, &by[0])?) else {
                unreachable!("`>=` gives a lower bound");
            };
            let Some(Gives::Upper(upper)) = gives(CompareOp::LtEq, cut(column, hi, &by[1])?) else {
                unreachable!("`<=` gives an upper bound");
            };
            (*c, Gives::Both(lower, upper))
        }
        Bound::In {
            operand,
            list,
            negated: false,
            ..
        } => {
            let Bound::Column(c) = &**operand else {
                return None;
            };
            let column = &columns[*c];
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
            (*c, Gives::Points(points))
        }
        Bound::IsNull { operand, negated } => {
            let Bound::Column(c) = &**operand else {
                return None;
            };
            let gives = if *negated {
                Gives::Lower(Limit::excluded(Value::Null))
            } else {
                Gives::Points(vec![Value::Null])
            };
            (*c, gives)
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
            let (Bound::Column(c), Pattern::Read(parts)) = (&**value, &**pattern) else {
                return None;
            };
            if own_collation(&columns[*c]) != Some(collation.as_str()) {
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
                column: *c,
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
