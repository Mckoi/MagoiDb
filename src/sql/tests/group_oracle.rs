//! The scan as the oracle of a grouping (`docs/sql-aggregates-plan.md`, sections 12,
//! 13 and 17, `group_oracle`): `oracle`'s twins and `model`'s rows; random aggregate
//! queries (a random `WHERE` as `oracle` makes them, none to two keys of columns and
//! `model`'s typed expressions, select items of aggregates over typed expressions and
//! of columns outside them, half with a `HAVING` that compares an aggregate or a column
//! with a constant, some `DISTINCT`, a random `ORDER BY`, a window), and random plain
//! `SELECT DISTINCT`s.
//!
//! - **The scan gives the reference's rows, in its order**, or the same error at the
//!   same span. The reference is written apart from the layer: `model`'s evaluator;
//!   groups found by comparing each row with every group by `reference_cmp`; a
//!   group's first row its row of lowest id and its shown row by the plan's section
//!   7; the aggregates in plain Rust; the groups in their keys' order; a stable sort.
//!   Its errors come in the executor's order: each row's `WHERE`, keys and arguments in
//!   turn; then each group's aggregates (a `sum` outside `i64`), in the keys' order;
//!   then the `HAVING` of every group; then the sort keys (for a `DISTINCT`, each row's
//!   outputs and, for a result row not met before, its sort keys).
//! - **The scan with the proofs** (`docs/sql-proofs-plan.md`, section 19): aggregates
//!   merged and the sort by a grouping's keys fire on these tables, which have no key. It
//!   gives the reference's rows in its order, or, where a `DISTINCT` was proved away, the
//!   same rows as a set, and with a window as many rows, each of the rows of the
//!   statement without its window; it fails only where the reference fails, and may run
//!   where it fails (a sort key left out).
//! - **A filter's conjuncts** (`docs/sql-filter-order-plan.md`, section 9): the scan and the
//!   scan with the proofs take them in the order written, as the reference does; the
//!   indexed twin's plans take them in the default order, those that cannot fail first, and
//!   are held to the rule below, which holds that plan's section 3 too (the `HAVING`s drawn
//!   here cannot fail).
//! - **The indexed twin gives the scan's rows, in the scan's order**, the proofs on in
//!   both, at a factor of 0, of `WALK_FACTOR` and of `u64::MAX`, ties at a `LIMIT`'s edge
//!   included (section 13); where the scan fails, an error some row gives, or the rows of
//!   the reference that passes over a row whose `WHERE` fails. So does the indexed twin as
//!   chosen at the factor of the table's length, and planned with no section of
//!   `docs/sql-heuristics-plan.md` on (`Tuning::NONE`) at the three factors (its section
//!   13).
//! - **A grouping read in its keys' order** (`docs/sql-ordered-reads-plan.md`, section 12):
//!   statements of their own, drawn by a generator apart, keyed on an index's columns,
//!   with a window and no sort key, or one of every key descending, each forced (the
//!   margin off) at three factors, the table's and under the one-row budget, against the
//!   map on the same table (the section off): its rows, in its order; where the map fails,
//!   a failure it may give, or rows, a group past the window never ended (its section
//!   15's third exception). The groups read backwards against the sort, exactly; and the
//!   scans with the proofs above meet them too.
//! - **Counts, ends and hops** (`docs/sql-new-reads-plan.md`, sections 9, 10 and 18):
//!   statements of their own, drawn by a generator apart, shaped to what those sections answer
//!   (no key, keys of an index's first columns, keys after a point; one `min` or `max` beside a
//!   column, so that an end shows its row among its ties, under a filter left now and then),
//!   each forced (the margin off) at three factors, the table's and under the one-row budget,
//!   against the map on the same table (counts, ends and hops off): its rows, in its order;
//!   where the map fails, a failure it may give, or rows; where the map runs and the scan
//!   fails, a failure some row gives (a fallback's scan meets rows the map's read does not).

use std::cmp::Ordering;
use std::collections::BTreeSet;

use super::model::{self, COLUMNS, E, Failure, Gen, K, e, key_collation, type_of, write};
use super::oracle::{indexes, random_where, twins};
use super::support::setup_tables;
use super::support::{
    ANALYSED_SEED, Facts, SUBJOINED_SEED, analysed, check_known, subjoined_share, written,
};
use crate::model::tables::{Type, Value};
use crate::sql::exec::note::{self, Rule};
use crate::sql::exec::{self, Factor, WALK_FACTOR};
use crate::sql::plan::{Choices, Counts, InOrder, Pick, Reads, Tuning};
use crate::sql::{self, Error, Params};
use crate::test_support::{Rng, reference_cmp};

/// A call of an aggregate: its name, its argument (`None` for `count(*)`), whether
/// `DISTINCT` is written inside, whether its TEXT values are compared under `nocase`,
/// and its span once written.
#[derive(Clone)]
struct Agg {
    f: &'static str,
    arg: Option<E>,
    distinct: bool,
    nocase: bool,
    span: (usize, usize),
}

/// A select item: an aggregate (its place among the query's), a column outside one,
/// or an expression of `model`'s, of the shown row's columns in an aggregate query.
#[derive(Clone)]
enum Item {
    Agg(usize),
    Col(usize),
    Expr(E),
}

/// What a `HAVING` compares with its constant.
#[derive(Clone)]
enum Operand {
    Agg(usize),
    Col(usize),
    /// A TEXT column with a collation written: `nocase` where true, else `binary`.
    Collated(usize, bool),
}

/// A sort key: a select item by its alias, an aggregate, or an expression.
#[derive(Clone)]
enum SortKey {
    Alias(usize),
    Agg(usize),
    Expr(E),
}

/// A random query.
#[derive(Clone)]
struct Query {
    distinct: bool,
    grouped: bool,
    items: Vec<Item>,
    filter: Option<E>,
    keys: Vec<E>,
    having: Option<(Operand, &'static str, Value)>,
    order: Vec<(SortKey, bool)>,
    window: Option<(u64, u64)>,
    aggs: Vec<Agg>,
}

/// An expression of `model`'s, of type `ty`, that a `GROUP BY` or an `ORDER BY` does
/// not take for a position.
fn not_a_position(g: &mut Gen, ty: Type) -> E {
    let x = g.of(ty, 2);
    if x.is_integer_literal() {
        e(K::Neg(Box::new(x)))
    } else {
        x
    }
}

/// A random aggregate: `count`, `sum`, `avg`, `min` or `max`, over an expression its
/// types take, `count(*)` now and then, `DISTINCT` one time in four.
fn random_agg(g: &mut Gen) -> Agg {
    let f = g.pick(&["count", "count", "sum", "avg", "min", "max"]);
    let arg = if f == "count" && g.rng.one_in(3) {
        None
    } else {
        let ty = match f {
            "sum" | "avg" => g.pick(&[Type::Integer, Type::Integer, Type::Real]),
            _ => g.any_type(),
        };
        Some(if matches!(f, "sum" | "avg") {
            g.stored(ty, 2)
        } else {
            g.of(ty, 2)
        })
    };
    let distinct = arg.is_some() && g.rng.one_in(4);
    let nocase = arg.as_ref().is_some_and(|x| key_collation(x) == "nocase");
    Agg {
        f,
        arg,
        distinct,
        nocase,
        span: (0, 0),
    }
}

/// The type of an aggregate's result, `None` for an untyped NULL.
fn agg_type(agg: &Agg) -> Option<Type> {
    match agg.f {
        "count" => Some(Type::Integer),
        "avg" => Some(Type::Real),
        _ => agg.arg.as_ref().and_then(type_of),
    }
}

fn random_query(g: &mut Gen) -> Query {
    let filter = g.rng.one_in(2).then(|| random_where(g, &indexes()));
    // One in four a plain `SELECT DISTINCT`.
    if g.rng.one_in(4) {
        let items = (0..1 + g.rng.below(2))
            .map(|_| {
                if g.rng.one_in(2) {
                    Item::Col(g.rng.below(COLUMNS.len() as u64) as usize)
                } else {
                    let ty = g.any_type();
                    Item::Expr(g.of(ty, 2))
                }
            })
            .collect();
        let order = random_order(g, 0, &mut Vec::new(), 1);
        return Query {
            distinct: true,
            grouped: false,
            items,
            filter,
            keys: Vec::new(),
            having: None,
            order,
            window: random_window(g),
            aggs: Vec::new(),
        };
    }
    let mut aggs = Vec::new();
    let keys: Vec<E> = (0..g.rng.below(3))
        .map(|_| {
            if g.rng.one_in(2) {
                e(K::Col(g.rng.below(COLUMNS.len() as u64) as usize))
            } else {
                let ty = g.any_type();
                not_a_position(g, ty)
            }
        })
        .collect();
    let mut items = Vec::new();
    for _ in 0..1 + g.rng.below(3) {
        match g.rng.below(4) {
            0 => items.push(Item::Col(g.rng.below(COLUMNS.len() as u64) as usize)),
            // An expression of the shown row's columns, which can fail: it is made for
            // the window's groups alone, or for every group under `DISTINCT`.
            1 => {
                let ty = g.any_type();
                items.push(Item::Expr(g.of(ty, 2)));
            }
            _ => {
                items.push(Item::Agg(aggs.len()));
                aggs.push(random_agg(g));
            }
        }
    }
    // With no key, an aggregate among the items makes it an aggregate query.
    if keys.is_empty() && aggs.is_empty() {
        items.push(Item::Agg(0));
        aggs.push(random_agg(g));
    }
    let having = g.rng.one_in(2).then(|| {
        let operand = if g.rng.one_in(3) {
            Operand::Col(g.rng.below(COLUMNS.len() as u64) as usize)
        } else if !aggs.is_empty() && g.rng.one_in(2) {
            Operand::Agg(g.rng.below(aggs.len() as u64) as usize)
        } else {
            aggs.push(random_agg(g));
            Operand::Agg(aggs.len() - 1)
        };
        let ty = match &operand {
            Operand::Col(c) | Operand::Collated(c, _) => Some(COLUMNS[*c].1),
            Operand::Agg(a) => agg_type(&aggs[*a]),
        }
        .unwrap_or(Type::Integer);
        let op = g.pick(&["=", "<>", "<", "<=", ">", ">="]);
        (operand, op, g.literal(ty))
    });
    let order = random_order(g, items.len(), &mut aggs, 3);
    Query {
        distinct: g.rng.one_in(5),
        grouped: true,
        items,
        filter,
        keys,
        having,
        order,
        window: random_window(g),
        aggs,
    }
}

/// Random sort keys, none to three: an item by its alias (of `items` items), an
/// aggregate (pushed to `aggs`, one in `agg_in` times when it may), a column, an
/// expression of `model`'s.
fn random_order(
    g: &mut Gen,
    items: usize,
    aggs: &mut Vec<Agg>,
    agg_in: u64,
) -> Vec<(SortKey, bool)> {
    let mut order = Vec::new();
    for _ in 0..g.rng.below(4) {
        let key = if items > 0 && g.rng.one_in(3) {
            SortKey::Alias(g.rng.below(items as u64) as usize)
        } else if agg_in > 1 && g.rng.one_in(agg_in) {
            // Its place is given when the text is written.
            aggs.push(random_agg(g));
            SortKey::Agg(usize::MAX)
        } else if g.rng.one_in(2) {
            SortKey::Expr(e(K::Col(g.rng.below(COLUMNS.len() as u64) as usize)))
        } else {
            let ty = g.any_type();
            SortKey::Expr(not_a_position(g, ty))
        };
        order.push((key, g.rng.one_in(2)));
    }
    order
}

fn random_window(g: &mut Gen) -> Option<(u64, u64)> {
    (!g.rng.one_in(3)).then(|| {
        let count = g.rng.below(6);
        let offset = if g.rng.one_in(2) { 0 } else { g.rng.below(4) };
        (offset, count)
    })
}

/// The query's text, on the table `sc`, its spans recorded in its expressions and its
/// aggregates; the aggregates of the sort keys given their places in `aggs`.
fn text_of(q: &mut Query) -> String {
    let mut text = String::from("SELECT ");
    if q.distinct {
        text.push_str("DISTINCT ");
    }
    // The aggregates are written in the order the binder binds them: the items', the
    // `HAVING`'s, the sort keys'. Those of the sort keys come last in `aggs`.
    let sort_aggs = q
        .order
        .iter()
        .filter(|(k, _)| matches!(k, SortKey::Agg(_)))
        .count();
    let first_sort_agg = q.aggs.len() - sort_aggs;
    let mut next_sort_agg = first_sort_agg;
    for (key, _) in &mut q.order {
        if let SortKey::Agg(a) = key {
            *a = next_sort_agg;
            next_sort_agg += 1;
        }
    }
    let write_agg = |agg: &mut Agg, text: &mut String| {
        let start = text.len();
        text.push_str(agg.f);
        text.push('(');
        if agg.distinct {
            text.push_str("DISTINCT ");
        }
        match &mut agg.arg {
            Some(arg) => write(arg, text),
            None => text.push('*'),
        }
        text.push(')');
        agg.span = (start, text.len());
    };
    for (i, item) in q.items.iter_mut().enumerate() {
        if i > 0 {
            text.push_str(", ");
        }
        match item {
            Item::Agg(a) => write_agg(&mut q.aggs[*a], &mut text),
            Item::Col(c) => text.push_str(COLUMNS[*c].0),
            Item::Expr(x) => write(x, &mut text),
        }
        text.push_str(&format!(" AS c{i}"));
    }
    text.push_str(" FROM sc");
    if let Some(filter) = &mut q.filter {
        text.push_str(" WHERE ");
        write(filter, &mut text);
    }
    if !q.keys.is_empty() {
        text.push_str(" GROUP BY ");
        for (i, key) in q.keys.iter_mut().enumerate() {
            if i > 0 {
                text.push_str(", ");
            }
            write(key, &mut text);
        }
    }
    if let Some((operand, op, value)) = &q.having {
        let (op, value) = (*op, value.clone());
        let operand = match operand {
            Operand::Agg(a) => Ok(*a),
            Operand::Col(c) => Err((*c, None)),
            Operand::Collated(c, nocase) => {
                Err((*c, Some(if *nocase { "nocase" } else { "binary" })))
            }
        };
        text.push_str(" HAVING ");
        match operand {
            // An aggregate of an item is written again, a second call of its own.
            Ok(a) if q.items.iter().any(|i| matches!(i, Item::Agg(x) if *x == a)) => {
                let mut copy = Agg {
                    f: q.aggs[a].f,
                    arg: q.aggs[a].arg.clone(),
                    distinct: q.aggs[a].distinct,
                    nocase: q.aggs[a].nocase,
                    span: (0, 0),
                };
                write_agg(&mut copy, &mut text);
                q.aggs.insert(first_sort_agg, copy);
                for (key, _) in &mut q.order {
                    if let SortKey::Agg(x) = key {
                        *x += 1;
                    }
                }
                q.having = Some((Operand::Agg(first_sort_agg), op, value.clone()));
            }
            Ok(a) => write_agg(&mut q.aggs[a], &mut text),
            Err((c, None)) => text.push_str(COLUMNS[c].0),
            Err((c, Some(collation))) => {
                text.push_str(&format!("{} COLLATE {collation}", COLUMNS[c].0));
            }
        }
        text.push_str(&format!(" {op} "));
        write(&mut e(K::Lit(value)), &mut text);
    }
    if !q.order.is_empty() {
        text.push_str(" ORDER BY ");
        let n = q.order.len();
        for i in 0..n {
            if i > 0 {
                text.push_str(", ");
            }
            let (key, descending) = &mut q.order[i];
            match key {
                SortKey::Alias(item) => text.push_str(&format!("c{item}")),
                SortKey::Agg(a) => write_agg(&mut q.aggs[*a], &mut text),
                SortKey::Expr(x) => write(x, &mut text),
            }
            if *descending {
                text.push_str(" DESC");
            }
        }
    }
    if let Some((offset, count)) = q.window {
        text.push_str(&format!(" LIMIT {count} OFFSET {offset}"));
    }
    text
}

/// Whether TEXT of a select item is compared under `nocase`: a column's own, an
/// expression's by the rule; an aggregate's result has no collation.
fn item_nocase(item: &Item) -> bool {
    match item {
        Item::Agg(_) => false,
        Item::Col(c) => COLUMNS[*c].2 == Some("nocase"),
        Item::Expr(x) => key_collation(x) == "nocase",
    }
}

fn key_nocase(q: &Query, key: &SortKey) -> bool {
    match key {
        SortKey::Alias(i) => item_nocase(&q.items[*i]),
        SortKey::Agg(_) => false,
        SortKey::Expr(x) => key_collation(x) == "nocase",
    }
}

/// Values compared place by place, each under `nocase` where its flag says, a key's
/// direction applied where given.
fn compare(nocase: &[bool], descending: &[bool], a: &[Value], b: &[Value]) -> Ordering {
    for (i, (x, y)) in a.iter().zip(b).enumerate() {
        let o = reference_cmp(nocase[i], x, y);
        let o = if descending.get(i).copied().unwrap_or(false) {
            o.reverse()
        } else {
            o
        };
        if o.is_ne() {
            return o;
        }
    }
    Ordering::Equal
}

/// An aggregate over the values of a group's rows, in the order read, in plain Rust.
fn aggregate(agg: &Agg, values: &[Option<Value>]) -> Result<Value, Failure> {
    let Some(_) = &agg.arg else {
        return Ok(Value::Integer(values.len() as i64));
    };
    let mut taken: Vec<&Value> = Vec::new();
    for v in values.iter().flatten() {
        if v.is_null() {
            continue;
        }
        if agg.distinct
            && taken
                .iter()
                .any(|t| reference_cmp(agg.nocase, t, v).is_eq())
        {
            continue;
        }
        taken.push(v);
    }
    let n = taken.len();
    Ok(match agg.f {
        "count" => Value::Integer(n as i64),
        _ if n == 0 => Value::Null,
        "sum" | "avg" => {
            let reals: Vec<f64> = taken
                .iter()
                .filter_map(|v| match v {
                    Value::Real(r) => Some(*r),
                    _ => None,
                })
                .collect();
            let ints: i128 = taken
                .iter()
                .map(|v| match v {
                    Value::Integer(i) => i128::from(*i),
                    _ => 0,
                })
                .sum();
            let real_sum = (!reals.is_empty()).then(|| reals.iter().fold(-0.0, |s, r| s + r));
            if agg.f == "avg" {
                Value::Real(real_sum.unwrap_or(ints as f64) / n as f64)
            } else if let Some(r) = real_sum {
                Value::Real(r)
            } else {
                match i64::try_from(ints) {
                    Ok(i) => Value::Integer(i),
                    Err(_) => return Err(("integer overflow", agg.span)),
                }
            }
        }
        "min" | "max" => {
            let want = if agg.f == "min" {
                Ordering::Less
            } else {
                Ordering::Greater
            };
            let mut best = taken[0];
            for v in &taken[1..] {
                if reference_cmp(agg.nocase, v, best) == want {
                    best = v;
                }
            }
            best.clone()
        }
        other => unreachable!("{other}"),
    })
}

/// A row of a group, and its aggregates' arguments' values (`None` for `count(*)`).
type Member<'a> = (&'a Vec<Value>, Vec<Option<Value>>);

/// A group row: its shown row and its aggregates' results.
type GroupRow = (Vec<Value>, Vec<Value>);

/// What the reference gives for `q`, over `rows` in row id order; with
/// `skip_failing`, a row whose `WHERE` fails is passed over. Its errors come in the
/// executor's order: one pass over the rows, each row's `WHERE`, then its keys and its
/// aggregates' arguments (for a plain `SELECT DISTINCT`, its outputs and, for a result
/// row not met before, its sort keys); then each group's aggregates, in the keys'
/// order; then the `HAVING` of every group; then, for each group kept, its outputs and
/// a new result row's sort keys under `DISTINCT`, or else its sort keys, and the
/// outputs of the window's groups alone, in the window's order.
fn reference(
    q: &Query,
    rows: &[Vec<Value>],
    skip_failing: bool,
    moved: bool,
) -> Result<Vec<Vec<Value>>, Failure> {
    if q.window.is_some_and(|(_, count)| count == 0) {
        return Ok(Vec::new());
    }
    // A `HAVING` on a key read as a conjunct of the `WHERE` after its own, where `moved`
    // (`docs/sql-conditions-plan.md`, section 10).
    let moved = moved && having_moves(q);
    let nocase: Vec<bool> = q.items.iter().map(item_nocase).collect();
    let key_nocase_: Vec<bool> = q.order.iter().map(|(k, _)| key_nocase(q, k)).collect();
    let descending: Vec<bool> = q.order.iter().map(|(_, d)| *d).collect();
    let kept = |row: &[Value]| -> Result<bool, Failure> {
        let written = match &q.filter {
            None => true,
            // Its conjuncts in turn, as the layer tests a filter (`model::keeps`).
            Some(filter) => match model::keeps(&model::filter_conjuncts(filter), row) {
                Err(_) if skip_failing => false,
                Err(f) => return Err(f),
                Ok(kept) => kept,
            },
        };
        Ok(written && (!moved || having_holds(q, row, &[])))
    };
    let item_value = |i: usize, row: &[Value], results: &[Value]| -> Result<Value, Failure> {
        match &q.items[i] {
            Item::Agg(a) => Ok(results[*a].clone()),
            Item::Col(c) => Ok(row[*c].clone()),
            Item::Expr(x) => model::eval(x, row),
        }
    };
    let item_values = |row: &[Value], results: &[Value]| -> Result<Vec<Value>, Failure> {
        (0..q.items.len())
            .map(|i| item_value(i, row, results))
            .collect()
    };
    let sort_values = |row: &[Value], results: &[Value]| -> Result<Vec<Value>, Failure> {
        q.order
            .iter()
            .map(|(key, _)| match key {
                SortKey::Alias(i) => item_value(*i, row, results),
                SortKey::Agg(a) => Ok(results[*a].clone()),
                SortKey::Expr(x) => model::eval(x, row),
            })
            .collect()
    };
    // For a `DISTINCT`, each result row that differs with the sort keys of the row
    // kept, the first met.
    let mut results: Vec<(Vec<Value>, Vec<Value>)> = Vec::new();
    let mut distinct =
        |made: Vec<Value>, row: &[Value], aggregates: &[Value]| -> Result<(), Failure> {
            if !results
                .iter()
                .any(|(r, _)| compare(&nocase, &[], r, &made).is_eq())
            {
                let keys = sort_values(row, aggregates)?;
                results.push((made, keys));
            }
            Ok(())
        };
    // Without `DISTINCT`: each group row kept, with its sort keys.
    let mut keyed: Vec<(Vec<Value>, GroupRow)> = Vec::new();
    if q.grouped {
        let key_nocase_g: Vec<bool> = q
            .keys
            .iter()
            .map(|k| key_collation(k) == "nocase")
            .collect();
        // Each group: its key values and its rows with their arguments' values.
        let mut groups: Vec<(Vec<Value>, Vec<Member<'_>>)> = Vec::new();
        for row in rows {
            if !kept(row)? {
                continue;
            }
            let keys = q
                .keys
                .iter()
                .map(|k| model::eval(k, row))
                .collect::<Result<Vec<_>, _>>()?;
            let args = q
                .aggs
                .iter()
                .map(|a| a.arg.as_ref().map(|x| model::eval(x, row)).transpose())
                .collect::<Result<Vec<_>, _>>()?;
            match groups
                .iter()
                .position(|g| compare(&key_nocase_g, &[], &g.0, &keys).is_eq())
            {
                Some(at) => groups[at].1.push((row, args)),
                None => groups.push((keys, vec![(row, args)])),
            }
        }
        if groups.is_empty() && q.keys.is_empty() {
            groups.push((Vec::new(), Vec::new()));
        }
        groups.sort_by(|a, b| compare(&key_nocase_g, &[], &a.0, &b.0));
        let extremes: Vec<usize> = (0..q.aggs.len())
            .filter(|&a| matches!(q.aggs[a].f, "min" | "max"))
            .collect();
        let shown_by = (extremes.len() == 1).then(|| extremes[0]);
        let null_row = vec![Value::Null; COLUMNS.len()];
        let mut held: Vec<(Vec<Value>, Vec<Value>)> = Vec::new();
        for (_, members) in &groups {
            let mut ended = Vec::new();
            for (a, agg) in q.aggs.iter().enumerate() {
                let values: Vec<Option<Value>> =
                    members.iter().map(|(_, args)| args[a].clone()).collect();
                ended.push(aggregate(agg, &values)?);
            }
            let mut shown: &[Value] = members.first().map_or(&null_row, |(row, _)| row);
            if let Some(a) = shown_by {
                let agg = &q.aggs[a];
                let want = if agg.f == "min" {
                    Ordering::Less
                } else {
                    Ordering::Greater
                };
                let mut best: Option<&Value> = None;
                for (row, args) in members {
                    let Some(v) = &args[a] else { continue };
                    if v.is_null() {
                        continue;
                    }
                    if best.is_none_or(|b| reference_cmp(agg.nocase, v, b) == want) {
                        best = Some(v);
                        shown = row;
                    }
                }
            }
            held.push((shown.to_vec(), ended));
        }
        // The `HAVING`, for every group, but where it moved.
        if !moved {
            held.retain(|(row, ended)| having_holds(q, row, ended));
        }
        for (row, ended) in held {
            if q.distinct {
                let made = item_values(&row, &ended)?;
                distinct(made, &row, &ended)?;
            } else {
                keyed.push((sort_values(&row, &ended)?, (row, ended)));
            }
        }
    } else {
        // A plain `SELECT DISTINCT`: its outputs, and a new result row's sort keys, as
        // each row is read.
        for row in rows {
            if !kept(row)? {
                continue;
            }
            let made = item_values(row, &[])?;
            distinct(made, row, &[])?;
        }
    }
    let (offset, count) = q.window.unwrap_or((0, u64::MAX));
    let (offset, count) = (offset as usize, count.min(usize::MAX as u64) as usize);
    if q.distinct {
        // The result rows in the order of their columns, then a stable sort.
        results.sort_by(|a, b| compare(&nocase, &[], &a.0, &b.0));
        results.sort_by(|a, b| compare(&key_nocase_, &descending, &a.1, &b.1));
        return Ok(results
            .into_iter()
            .skip(offset)
            .take(count)
            .map(|(made, _)| made)
            .collect());
    }
    keyed.sort_by(|a, b| compare(&key_nocase_, &descending, &a.0, &b.0));
    keyed
        .into_iter()
        .skip(offset)
        .take(count)
        .map(|(_, (row, ended))| item_values(&row, &ended))
        .collect()
}

/// Every error the query can give: of any row's `WHERE`, keys, arguments, outputs and
/// sort keys, the row of NULLs included, and a `sum`'s overflow.
fn every_failure(q: &Query, rows: &[Vec<Value>]) -> BTreeSet<Failure> {
    let mut all = BTreeSet::new();
    let null_row = vec![Value::Null; COLUMNS.len()];
    for row in rows.iter().chain([&null_row]) {
        let mut xs: Vec<&E> = q.filter.iter().chain(&q.keys).collect();
        xs.extend(q.aggs.iter().filter_map(|a| a.arg.as_ref()));
        xs.extend(q.items.iter().filter_map(|i| match i {
            Item::Expr(x) => Some(x),
            _ => None,
        }));
        xs.extend(q.order.iter().filter_map(|(k, _)| match k {
            SortKey::Expr(x) => Some(x),
            _ => None,
        }));
        for x in xs {
            if let Err(f) = model::eval(x, row) {
                all.insert(f);
            }
        }
    }
    for agg in &q.aggs {
        if agg.f == "sum" {
            all.insert(("integer overflow", agg.span));
        }
    }
    all
}

/// The rows of a run, or its evaluation error.
fn result(run: Result<sql::ResultSet, Error>, text: &str) -> Result<Vec<Vec<Value>>, Failure> {
    match run {
        Ok(result) => Ok(result.rows().to_vec()),
        Err(Error::Evaluation { what, span }) => Err((what, (span.start, span.end))),
        Err(err) => panic!("{text}: {err:?}"),
    }
}

#[derive(Debug, Default)]
struct Seen {
    /// The scans with the proofs whose groups read backwards
    /// (`docs/sql-ordered-reads-plan.md`, section 12).
    backward: u64,
    /// Plans made under `Counts::Always` that counted a range, and statements whose second
    /// candidate's plan differed from the first's (`docs/sql-counts-plan.md`, section 12).
    counted: u64,
    two_candidates: u64,
    /// Statements planned again after `ANALYZE` (`docs/sql-statistics-plan.md`, section
    /// 12), and those whose plan read a table's rows from its statistics.
    analysed_ran: u64,
    analysed_met: u64,
    statements: u64,
    grouped: u64,
    distinct: u64,
    having: u64,
    several_groups: u64,
    overflow: u64,
    scan_failed: u64,
    through_an_index: u64,
    index_ran_where_scan_failed: u64,
    rows: u64,
    /// Plans a conjunct of whose `HAVING` moved to the `WHERE`
    /// (`docs/sql-conditions-plan.md`, section 10).
    moved: u64,
    /// The scans with the proofs each of their rules fired on
    /// (`docs/sql-proofs-plan.md`): aggregates merged, a `DISTINCT` proved away, sort
    /// keys dropped; and those that ran where the reference failed.
    merged: u64,
    distinct_proved: u64,
    keys_dropped: u64,
    proved_ran_where_reference_failed: u64,
    /// Runs of the indexed twin planned with no section of `docs/sql-heuristics-plan.md`
    /// on, and as chosen at the factor of the table's length (its section 13).
    untuned: u64,
    measured: u64,
}

/// `rows` sorted, so that two lists of the same rows compare as sets.
fn sorted(rows: &[Vec<Value>]) -> Vec<String> {
    let mut all: Vec<String> = rows.iter().map(|r| format!("{r:?}")).collect();
    all.sort();
    all
}

/// Whether `q`'s `HAVING`, if it has one, holds for a group showing `row` whose
/// aggregates ended as `ended`.
fn having_holds(q: &Query, row: &[Value], ended: &[Value]) -> bool {
    let Some((operand, op, value)) = &q.having else {
        return true;
    };
    let (v, nocase) = match operand {
        Operand::Agg(a) => (&ended[*a], false),
        Operand::Col(c) => (&row[*c], COLUMNS[*c].2 == Some("nocase")),
        Operand::Collated(c, nocase) => (&row[*c], *nocase),
    };
    if v.is_null() {
        return false;
    }
    let o = reference_cmp(nocase, v, value);
    match *op {
        "=" => o.is_eq(),
        "<>" => o.is_ne(),
        "<" => o.is_lt(),
        "<=" => o.is_le(),
        ">" => o.is_gt(),
        _ => o.is_ge(),
    }
}

/// Whether `q`'s `HAVING` is one that moves to the `WHERE` (`docs/sql-conditions-plan.md`,
/// section 10), worked out here again: of a `GROUP BY`, a column compared with a constant,
/// a key of it bare, in the key's collation, which is a `COLLATE` written on the key, else
/// the column's own.
fn having_moves(q: &Query) -> bool {
    let Some((operand, ..)) = &q.having else {
        return false;
    };
    let nocase_of = |c: usize| COLUMNS[c].2 == Some("nocase");
    let (c, nocase) = match operand {
        Operand::Agg(_) => return false,
        Operand::Col(c) => (*c, nocase_of(*c)),
        Operand::Collated(c, nocase) => (*c, *nocase),
    };
    let text = COLUMNS[c].1 == Type::Text;
    (q.keys.iter()).any(|k| match k.kind() {
        K::Col(k) => *k == c && (!text || nocase_of(c) == nocase),
        K::Collate(x, collation) => {
            matches!(x.kind(), K::Col(k) if *k == c) && (*collation == "nocase") == nocase
        }
        _ => false,
    })
}

/// `q`'s `HAVING`, where it has none, one time in two a key's column of a `GROUP BY`
/// compared with a constant (`docs/sql-conditions-plan.md`, section 10): bare, or for a TEXT one one time
/// in two with a collation written, its own or the other, which moves to the `WHERE` only
/// in the key's. Drawn by `extra`, so that every query drawn before is drawn as it was.
fn on_a_key(extra: &mut Rng, q: &mut Query) {
    let mut g = Gen { rng: extra };
    if !q.grouped || q.having.is_some() || !g.rng.one_in(2) {
        return;
    }
    let columns: Vec<usize> = (q.keys.iter())
        .filter_map(|k| match k.kind() {
            K::Col(c) => Some(*c),
            K::Collate(x, _) => match x.kind() {
                K::Col(c) => Some(*c),
                _ => None,
            },
            _ => None,
        })
        .collect();
    if columns.is_empty() {
        return;
    }
    let c = g.pick(&columns);
    let operand = if COLUMNS[c].1 == Type::Text && g.rng.one_in(2) {
        Operand::Collated(c, g.rng.one_in(2))
    } else {
        Operand::Col(c)
    };
    let op = g.pick(&["=", "<>", "<", "<=", ">", ">="]);
    q.having = Some((operand, op, g.literal(COLUMNS[c].1)));
}

#[test]
fn a_grouping_through_an_index_gives_what_the_scan_gives() {
    let mut facts = Facts::default();
    let (_c, _magoi, db) = setup_tables("sql_group_oracle");
    let mut rng = Rng::new(4242);
    let mut extra = Rng::new(4242 ^ 0x5eed);
    let rows = model::rows(&mut rng, 60);
    let mut tx = db.begin().unwrap();
    twins(&mut tx, &rows);
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    let mut with_statistics = analysed(&db);
    let mut share = Rng::new(ANALYSED_SEED);
    // A share planned with its subqueries made joins, drawn apart
    // (`docs/sql-subquery-joins-plan.md`, section 18), and those a rule fired on.
    let mut joined_share = Rng::new(SUBJOINED_SEED);
    let (mut subjoined_ran, mut subjoined_met) = (0, 0);
    let mut seen = Seen::default();
    for _ in 0..800 {
        let mut g = Gen { rng: &mut rng };
        let mut q = random_query(&mut g);
        on_a_key(&mut extra, &mut q);
        let text = text_of(&mut q);
        let from = text.find(" FROM sc").unwrap();
        let on_index = format!("{} FROM ix{}", &text[..from], &text[from + 8..]);
        seen.statements += 1;
        seen.grouped += u64::from(q.grouped);
        seen.distinct += u64::from(q.distinct);
        seen.having += u64::from(q.having.is_some());
        // The scan, against the reference.
        let want = reference(&q, &rows, false, false);
        let prepared = sql::prepare(&text).unwrap();
        let reference_choices = written(&Choices {
            reads: Reads::Held,
            ..Choices::default()
        });
        let plan =
            sql::create_plan_with(&tx, &prepared, &Params::new(), &reference_choices).unwrap();
        let scan = result(exec::run(&mut tx, plan), &text);
        match (&scan, &want) {
            (Ok(got), Ok(made)) => assert_eq!(got, made, "{text}"),
            (Err(f), Err(g)) => assert_eq!(f, g, "{text}"),
            other => panic!("{text}: {other:?}"),
        }
        seen.scan_failed += u64::from(scan.is_err());
        if let Ok(rows) = &scan {
            check_known(&tx, &text, rows, true, &mut facts);
        }
        seen.overflow += u64::from(matches!(&scan, Err(("integer overflow", _))));
        if q.grouped && scan.as_ref().is_ok_and(|r| r.len() > 1) {
            seen.several_groups += 1;
        }
        // The scan with the proofs, against the reference (`docs/sql-proofs-plan.md`,
        // section 19).
        note::rules();
        let as_written = written(&Choices::default());
        let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &as_written).unwrap();
        let fired = note::rules();
        seen.backward += u64::from(format!("{:?}", plan.0).contains("backward: true"));
        seen.merged += u64::from(fired[Rule::Merged as usize] > 0);
        seen.distinct_proved += u64::from(fired[Rule::Distinct as usize] > 0);
        seen.keys_dropped += u64::from(fired[Rule::Keys as usize] > 0);
        let proved = result(exec::run(&mut tx, plan), &text);
        match (&scan, &proved) {
            (Ok(want), Ok(got)) if fired[Rule::Distinct as usize] == 0 => {
                assert_eq!(got, want, "{text}, with the proofs");
            }
            (Ok(want), Ok(got)) => match q.window {
                None => assert_eq!(sorted(got), sorted(want), "{text}, with the proofs"),
                Some((offset, count)) => {
                    let whole = Query {
                        window: None,
                        ..q.clone()
                    };
                    let Ok(all) = reference(&whole, &rows, false, false) else {
                        panic!("{text}: no window, and the reference fails");
                    };
                    let n = (count as usize).min(all.len().saturating_sub(offset as usize));
                    assert_eq!(got.len(), n, "{text}, with the proofs");
                    let mut left = sorted(&all);
                    for row in got {
                        let at = left.iter().position(|r| *r == format!("{row:?}"));
                        left.remove(at.unwrap_or_else(|| panic!("{text}: {row:?}")));
                    }
                }
            },
            (Ok(_), Err(f)) => panic!("{text}: with the proofs, failed where it ran: {f:?}"),
            // A statement that fails today may run where a rule took an evaluation away
            // (stage 1's `HAVING` on a key moved to the `WHERE` among them).
            (Err(_), Ok(_)) => {
                assert!(
                    [Rule::Having, Rule::Merged, Rule::Distinct, Rule::Keys]
                        .iter()
                        .any(|&r| fired[r as usize] > 0),
                    "{text}: with the proofs, ran where the reference failed and no rule fired"
                );
                seen.proved_ran_where_reference_failed += 1;
            }
            (Err(_), Err(_)) => {}
        }
        let scan = proved;
        // The indexed twin, three ways.
        let prepared = sql::prepare(&on_index).unwrap();
        note::rules();
        let plan = sql::create_plan(&tx, &prepared, &Params::new()).unwrap();
        seen.moved += u64::from(note::rules()[Rule::Having as usize] > 0);
        super::support::check_text(&plan);
        let debug = format!("{plan:?}");
        if debug.contains("access: Index") {
            // In row id order, or, for a window's few rows, in its keys' order, giving up onto
            // a fallback (`docs/sql-ordered-reads-plan.md`, section 12).
            assert!(
                debug.contains("ids: Sorted")
                    || debug.contains("ids: In") && debug.contains("then: Then"),
                "{debug}"
            );
            seen.through_an_index += 1;
        }
        let failures = every_failure(&q, &rows);
        let alternative = reference(&q, &rows, true, false);
        // Where the `HAVING` moved, the plan reads only the rows it keeps.
        let moved = [false, true].map(|skip| reference(&q, &rows, skip, true));
        // Three factors; as chosen at the factor of the table's length, and with no section
        // of `docs/sql-heuristics-plan.md` on at three factors (its section 13); and every
        // other statement under `Counts::Always`, its read by cost (every range counted) and
        // as each of its first four candidates (nothing counted; `docs/sql-counts-plan.md`,
        // section 12), whose rows a grouping reads in row id order by any index.
        let fixed = [0, WALK_FACTOR, u64::MAX].map(Factor::Fixed);
        let mut runs: Vec<(Option<Pick>, Option<Tuning>, Factor)> =
            fixed.map(|f| (None, None, f)).to_vec();
        runs.push((None, None, Factor::Measured));
        runs.extend(fixed.map(|f| (None, Some(Tuning::NONE), f)));
        if seen.through_an_index % 2 == 0 {
            runs.extend(
                [
                    Pick::Chosen,
                    Pick::Nth(0),
                    Pick::Nth(1),
                    Pick::Nth(2),
                    Pick::Nth(3),
                ]
                .map(|p| (Some(p), None, Factor::Fixed(WALK_FACTOR))),
            );
        }
        let mut picked: Vec<String> = Vec::new();
        for (pick, tuning, factor) in runs {
            // The runs as they were before section 13's, which the counts below are of.
            let before = tuning.is_none() && factor != Factor::Measured;
            note::counts();
            let plan = match pick {
                None if tuning.is_none() => {
                    sql::create_plan(&tx, &prepared, &Params::new()).unwrap()
                }
                None => {
                    let choices = Choices {
                        tuning,
                        ..Choices::default()
                    };
                    let plan =
                        sql::create_plan_with(&tx, &prepared, &Params::new(), &choices).unwrap();
                    super::support::check_text(&plan);
                    plan
                }
                Some(pick) => {
                    let choices = Choices {
                        counts: Some(Counts::Always),
                        pick: Some(pick),
                        ..Choices::default()
                    };
                    let plan =
                        sql::create_plan_with(&tx, &prepared, &Params::new(), &choices).unwrap();
                    super::support::check_text(&plan);
                    picked.push(format!("{:?}", plan.0));
                    seen.counted += u64::from(note::counts() > 0);
                    plan
                }
            };
            let got = result(exec::run_with(&mut tx, plan, factor), &on_index);
            let context = format!("{on_index} with {factor:?}, {pick:?}, {tuning:?}");
            match (&scan, &got) {
                (Ok(scanned), Ok(got)) => assert_eq!(got, scanned, "{context}"),
                (Ok(_), Err(f)) => panic!("{context}: failed where the scan ran: {f:?}"),
                (Err(_), Err(f)) => assert!(failures.contains(f), "{context}: {f:?}"),
                (Err(_), Ok(got)) => {
                    let readings: Vec<&Vec<Vec<Value>>> = [&alternative, &moved[0], &moved[1]]
                        .into_iter()
                        .flatten()
                        .collect();
                    assert!(
                        !readings.is_empty(),
                        "{context}: ran where every reading fails: {got:?}"
                    );
                    assert!(readings.contains(&got), "{context}: {got:?}");
                    seen.index_ran_where_scan_failed +=
                        u64::from(before && factor == Factor::Fixed(0));
                }
            }
            if let Ok(got) = &got
                && before
            {
                seen.rows += got.len() as u64;
            }
            seen.untuned += u64::from(tuning.is_some());
            seen.measured += u64::from(factor == Factor::Measured);
        }
        seen.two_candidates += u64::from(picked.len() > 2 && picked[1] != picked[2]);
        // A share planned again after `ANALYZE`, as chosen: the same rows, or where the
        // scan fails one of the failures or readings it may give.
        if share.one_in(3) {
            note::analysed_reads();
            let atx = &mut with_statistics;
            let plan = sql::create_plan(atx, &prepared, &Params::new()).unwrap();
            seen.analysed_met += u64::from(note::analysed_reads() > 0);
            super::support::check_text(&plan);
            let got = result(exec::run_with(atx, plan, WALK_FACTOR), &on_index);
            let context = format!("{on_index}, analysed");
            match (&scan, &got) {
                (Ok(scanned), Ok(got)) => assert_eq!(got, scanned, "{context}"),
                (Ok(_), Err(f)) => panic!("{context}: failed where the scan ran: {f:?}"),
                (Err(_), Err(f)) => assert!(failures.contains(f), "{context}: {f:?}"),
                (Err(_), Ok(got)) => {
                    let readings: Vec<&Vec<Vec<Value>>> = [&alternative, &moved[0], &moved[1]]
                        .into_iter()
                        .flatten()
                        .collect();
                    assert!(readings.contains(&got), "{context}: {got:?}");
                }
            }
            seen.analysed_ran += 1;
        }
        // A share with a correlated `EXISTS` on `i`, whose order is not the rows' (the
        // statement's rows then those of `i` not NULL, the reference's on the same text),
        // made a join: a grouping's and a `DISTINCT`'s rows in the reference's sequence, the
        // set never read first.
        if joined_share.one_in(3) && !(q.window.is_some() && q.order.is_empty()) {
            // On the indexed twin, its length given long, so that the set read first and
            // `ix` looked up by its key would cost less, where the set may be first.
            let exists = "EXISTS (SELECT 1 FROM ix x WHERE x.i = ix.i)";
            let sequence = q.grouped || q.distinct;
            let long = Some(&[1_000_000][..]);
            subjoined_met += u64::from(subjoined_share(&mut tx, &on_index, exists, sequence, long));
            subjoined_ran += 1;
        }
    }
    eprintln!("group_oracle: {seen:?}");
    eprintln!("group_oracle: {subjoined_ran} planned with joins, {subjoined_met} made one");
    assert!(
        subjoined_met > 50,
        "{subjoined_ran} planned with joins, {subjoined_met} made one"
    );
    assert!(
        seen.grouped > 500 && seen.distinct > 250 && seen.having > 250,
        "{seen:?}"
    );
    assert!(
        seen.several_groups > 50 && seen.through_an_index > 250,
        "{seen:?}"
    );
    assert!(seen.scan_failed > 50 && seen.overflow > 20, "{seen:?}");
    assert!(
        seen.index_ran_where_scan_failed > 2 && seen.rows > 3_000,
        "{seen:?}"
    );
    assert!(seen.moved > 50, "{seen:?}");
    assert!(
        seen.merged > 20 && seen.distinct_proved > 20 && seen.keys_dropped > 20,
        "{seen:?}"
    );
    assert!(seen.counted > 40 && seen.two_candidates > 40, "{seen:?}");
    assert!(
        seen.analysed_ran > 100 && seen.analysed_met > 10,
        "{seen:?}"
    );
    assert!(seen.untuned > 0 && seen.measured > 0, "{seen:?}");
    assert!(seen.backward > 0, "{seen:?}");
    facts.require("group_oracle", &["not null", "unique", "one row", "order"]);
}

/// The checks of a grouping read in its keys' order (`docs/sql-ordered-reads-plan.md`,
/// sections 12 and 17), on `group_oracle`'s twins and rows: statements of `random_query`'s
/// drawn by a generator of their own, each made a grouping by an index's columns, in its
/// order, with a window, and no sort key or, one time in three, every key descending.
#[test]
fn a_grouping_in_its_keys_order_gives_what_the_map_gives() {
    let (_c, _magoi, db) = setup_tables("sql_group_oracle_in_order");
    let mut rng = Rng::new(4242);
    let rows = model::rows(&mut rng, 60);
    let mut tx = db.begin().unwrap();
    twins(&mut tx, &rows);
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    let mut keyed = Rng::new(0x6b65_7965_6421);
    let all = indexes();
    let forced = Choices {
        in_order: Some(InOrder {
            margin: false,
            ..InOrder::ALL
        }),
        ..Choices::default()
    };
    let map = Choices {
        in_order: Some(InOrder {
            groups: false,
            ..InOrder::ALL
        }),
        ..Choices::default()
    };
    let (mut statements, mut in_order, mut backward, mut ran_where_failed) = (0, 0, 0, 0);
    let mut runs = 0;
    for _ in 0..400 {
        let mut g = Gen { rng: &mut keyed };
        let mut q = random_query(&mut g);
        if !q.grouped {
            continue;
        }
        // The keys an index's columns; no sort key, or every key descending; a window.
        let ix = &all[g.rng.below(all.len() as u64) as usize];
        let columns: Vec<usize> = (ix.columns().iter())
            .map(|c| COLUMNS.iter().position(|(n, ..)| n == c).expect("a column"))
            .collect();
        q.keys = columns.iter().map(|&c| e(K::Col(c))).collect();
        let sort_aggs = (q.order.iter())
            .filter(|(k, _)| matches!(k, SortKey::Agg(_)))
            .count();
        q.aggs.truncate(q.aggs.len() - sort_aggs);
        q.order = match g.rng.one_in(3) {
            true => (columns.iter())
                .map(|&c| (SortKey::Expr(e(K::Col(c))), true))
                .collect(),
            false => Vec::new(),
        };
        q.window = Some((g.rng.below(3), 1 + g.rng.below(4)));
        q.distinct = false;
        let text = text_of(&mut q);
        let from = text.find(" FROM sc").unwrap();
        let on_index = format!("{} FROM ix{}", &text[..from], &text[from + 8..]);
        statements += 1;
        let prepared = sql::prepare(&on_index).unwrap();
        let mapped = sql::create_plan_with(&tx, &prepared, &Params::new(), &map).unwrap();
        let mapped = result(exec::run_with(&mut tx, mapped, WALK_FACTOR), &on_index);
        let failures = every_failure(&q, &rows);
        // As chosen: the groups read backwards, against the sort.
        let plan = sql::create_plan(&tx, &prepared, &Params::new()).unwrap();
        super::support::check_text(&plan);
        if format!("{:?}", plan.0).contains("backward: true") {
            backward += 1;
            let got = result(exec::run_with(&mut tx, plan, WALK_FACTOR), &on_index);
            match (&mapped, &got) {
                (Ok(want), Ok(got)) => assert_eq!(got, want, "{on_index}, backward"),
                (Err(f), Err(g)) => assert_eq!(f, g, "{on_index}, backward"),
                other => panic!("{on_index}, backward: {other:?}"),
            }
        }
        let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &forced).unwrap();
        super::support::check_text(&plan);
        if !format!("{:?}", plan.0).contains("InIndexOrder") {
            continue;
        }
        in_order += 1;
        for (factor, one_row) in [
            (Factor::Fixed(0), false),
            (Factor::Fixed(WALK_FACTOR), false),
            (Factor::Fixed(u64::MAX), false),
            (Factor::Measured, false),
            (Factor::Fixed(0), true),
        ] {
            let plan = sql::Plan(plan.0.clone(), crate::sql::plan::Explain::No);
            let was = exec::order::budget::set(one_row);
            let got = result(exec::run_with(&mut tx, plan, factor), &on_index);
            exec::order::budget::set(was);
            runs += 1;
            let context = format!("{on_index} in order, {factor:?}, one row {one_row}");
            match (&mapped, &got) {
                (Ok(want), Ok(got)) => assert_eq!(got, want, "{context}"),
                (Ok(_), Err(f)) => panic!("{context}: failed where the map ran: {f:?}"),
                (Err(_), Err(f)) => assert!(failures.contains(f), "{context}: {f:?}"),
                (Err(_), Ok(_)) => ran_where_failed += 1,
            }
        }
    }
    eprintln!(
        "group_oracle in order: {statements} statements, {in_order} read in order ({runs} \
         runs, {ran_where_failed} ran where the map failed), {backward} read backwards"
    );
    assert!(
        statements > 200 && in_order > 100 && backward > 30,
        "{statements} {in_order} {backward}"
    );
}

/// Sections 9 and 10 of `docs/sql-new-reads-plan.md` (its section 18), on `group_oracle`'s twins
/// and rows: statements of `random_query`'s, drawn by a generator of their own, made the forms
/// those sections answer. Each is on one index: one time in two no key (section 9), else keys of
/// the index's first columns (section 10); two aggregates in three a `count(*)`, or a `count`, a
/// `min` or a `max` of a bare column of the index (the one after the keys, or its first), the
/// rest `random_query`'s (a form the sections turn away, read as the map reads it); its items,
/// `HAVING`, sort keys and window as drawn, so that a group shows a row now and then. Each is
/// planned with the new reads forced (the margin off) and against the map (counts, ends and hops
/// off, the margin off too, so that both read the table the same way), at three factors, the
/// table's, and under the one-row budget: the map's rows, in its order; where the map fails, a
/// failure some row gives, or rows (an end or a hop evaluates only the rows it reads). Counted:
/// those answered by a count, by an end, by hops; those showing a row, with a filter left, over
/// no row, over all NULLs and in `nocase`.
#[test]
fn counts_ends_and_hops_give_what_the_map_gives() {
    use crate::sql::plan::{NewReads, Node};
    let (_c, _magoi, db) = setup_tables("sql_group_oracle_new_reads");
    let mut rng = Rng::new(4242);
    let rows = model::rows(&mut rng, 60);
    let mut tx = db.begin().unwrap();
    twins(&mut tx, &rows);
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    let mut drawn = Rng::new(0x6e65_7752_6561_6473);
    let all = indexes();
    let forced = Choices {
        new_reads: Some(NewReads {
            margin: false,
            ..NewReads::ALL
        }),
        ..Choices::default()
    };
    let map = Choices {
        new_reads: Some(NewReads {
            margin: false,
            counted: false,
            ends: false,
            hops: false,
            ..NewReads::ALL
        }),
        ..Choices::default()
    };
    let n_column = COLUMNS.iter().position(|(n, ..)| *n == "n").expect("n");
    #[derive(Debug, Default)]
    struct Met {
        statements: u64,
        counts: u64,
        ends: u64,
        hops: u64,
        turned_away: u64,
        shown: u64,
        filtered: u64,
        no_row: u64,
        all_nulls: u64,
        nocase: u64,
        runs: u64,
        ran_where_failed: u64,
        failed_where_the_map_ran: u64,
        /// Ends that show their row, and of those `max`s with a filter left.
        ends_shown: u64,
        max_filtered_shown: u64,
    }
    let mut met = Met::default();
    for _ in 0..800 {
        let mut g = Gen { rng: &mut drawn };
        let mut q = random_query(&mut g);
        if !q.grouped {
            continue;
        }
        let ix = &all[g.rng.below(all.len() as u64) as usize];
        let columns: Vec<usize> = (ix.columns().iter())
            .map(|c| COLUMNS.iter().position(|(n, ..)| n == c).expect("a column"))
            .collect();
        // Three shapes: no key (section 9), its `WHERE` none, one of the first column's
        // conjuncts (an end's points), its `IS NULL` (every value NULL), a BOOLEAN of `model`'s
        // (a filter left) or the one drawn; keys of the index's first columns, no `WHERE` three
        // times in four (section 10); and, on an index of several columns, a point of a row's
        // value on its first and keys of the columns after it (a hop's points).
        let shape = match columns.len() {
            1 => g.rng.below(2),
            _ => g.rng.below(3),
        };
        let (first, keys) = match shape {
            0 => (0, 0),
            1 => (0, 1 + g.rng.below(columns.len() as u64) as usize),
            _ => (1, 1 + g.rng.below(columns.len() as u64 - 1) as usize),
        };
        // With no key, an aggregate among the items makes it an aggregate query.
        if keys == 0 && !q.items.iter().any(|i| matches!(i, Item::Agg(_))) {
            continue;
        }
        q.keys = (columns[first..first + keys].iter())
            .map(|&c| e(K::Col(c)))
            .collect();
        let next = columns.get(first + keys).copied().unwrap_or(columns[0]);
        q.filter = match shape {
            0 => match g.rng.below(5) {
                0 => None,
                1 => Some(super::oracle::conjunct(&mut g, columns[0])),
                2 => Some(e(K::IsNull(Box::new(e(K::Col(columns[0]))), false))),
                3 => Some(g.of(Type::Boolean, 2)),
                _ => q.filter.take(),
            },
            1 => q.filter.take().filter(|_| g.rng.one_in(4)),
            _ => {
                let c = columns[0];
                match &rows[g.rng.below(rows.len() as u64) as usize][c] {
                    Value::Real(r) if !r.is_finite() => Some(super::oracle::conjunct(&mut g, c)),
                    value => Some(e(K::Cmp(
                        "=",
                        Box::new(e(K::Col(c))),
                        Box::new(e(K::Lit(value.clone()))),
                    ))),
                }
            }
        };
        // Three in four shaped whole: every aggregate made again, an item of an expression made
        // a column, a `HAVING` of a column dropped, and one time in two no sort key. Else two
        // aggregates in three made again, the rest as drawn.
        let whole = !g.rng.one_in(4);
        if whole {
            // An item of a column one of the keys one time in two, so that the row shown is
            // any row of its group.
            for item in &mut q.items {
                if let Item::Expr(_) | Item::Col(_) = item {
                    let c = match keys > 0 && g.rng.one_in(2) {
                        true => columns[first + g.rng.below(keys as u64) as usize],
                        false => columns[g.rng.below(columns.len() as u64) as usize],
                    };
                    *item = Item::Col(c);
                }
            }
            if let Some((Operand::Col(_) | Operand::Collated(..), ..)) = &q.having {
                q.having = None;
            }
            if g.rng.one_in(2) {
                let sort_aggs = (q.order.iter())
                    .filter(|(k, _)| matches!(k, SortKey::Agg(_)))
                    .count();
                q.aggs.truncate(q.aggs.len() - sort_aggs);
                q.order.clear();
            }
        }
        for agg in &mut q.aggs {
            if !whole && g.rng.one_in(3) {
                continue;
            }
            let f = g.pick(&["count", "count", "min", "max"]);
            // Under keys, a `count` of a column (all are nullable here) is turned away: one
            // in four.
            let star = match keys {
                0 => g.rng.one_in(3),
                _ => !g.rng.one_in(4),
            };
            let arg = match f == "count" && star {
                true => None,
                false => Some(e(K::Col(if g.rng.one_in(4) { columns[0] } else { next }))),
            };
            *agg = Agg {
                f,
                nocase: arg.as_ref().is_some_and(|x| key_collation(x) == "nocase"),
                arg,
                distinct: false,
                span: (0, 0),
            };
        }
        // A `HAVING` of an aggregate made again compares it with a constant of its type.
        if let Some((Operand::Agg(a), _, value)) = &mut q.having {
            *value = g.literal(agg_type(&q.aggs[*a]).unwrap_or(Type::Integer));
        }
        q.distinct = q.distinct && g.rng.one_in(2);
        // One time in two with no key, one `min` or `max` of the index's first column beside a
        // column, so that the row of the extreme is shown: its ties in row id order, or, on an
        // index with a later column, in that column's order, which turns the end away; under
        // the filters above, one left now and then.
        if keys == 0 && g.rng.one_in(2) {
            let arg = e(K::Col(columns[0]));
            q.aggs = vec![Agg {
                f: g.pick(&["min", "max"]),
                nocase: key_collation(&arg) == "nocase",
                arg: Some(arg),
                distinct: false,
                span: (0, 0),
            }];
            let c = g.rng.below(COLUMNS.len() as u64) as usize;
            q.items = vec![Item::Agg(0), Item::Col(c)];
            q.having = None;
            q.order.clear();
            q.distinct = false;
            // One time in two a filter left that drops the rows of one value of another
            // column, and may drop the first of the extreme's ties.
            let other = g.rng.below(COLUMNS.len() as u64) as usize;
            let value = &rows[g.rng.below(rows.len() as u64) as usize][other];
            let finite = !matches!(value, Value::Real(r) if !r.is_finite());
            if other != columns[0] && finite && g.rng.one_in(2) {
                let equal = K::Cmp(
                    "=",
                    Box::new(e(K::Col(other))),
                    Box::new(e(K::Lit(value.clone()))),
                );
                q.filter = Some(e(K::Not(Box::new(e(equal)))));
            }
        }
        let text = text_of(&mut q);
        let from = text.find(" FROM sc").unwrap();
        let on_index = format!("{} FROM ix{}", &text[..from], &text[from + 8..]);
        met.statements += 1;
        let prepared = sql::prepare(&on_index).unwrap();
        let mapped = sql::create_plan_with(&tx, &prepared, &Params::new(), &map).unwrap();
        let mapped = result(exec::run_with(&mut tx, mapped, WALK_FACTOR), &on_index);
        let failures = every_failure(&q, &rows);
        let scan_fails = reference(&q, &rows, false, false).is_err();
        let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &forced).unwrap();
        super::support::check_text(&plan);
        let debug = format!("{:?}", plan.0);
        let (counts, ends) = (
            debug.contains("Count { index"),
            debug.contains("End { index"),
        );
        let hops = debug.contains("hops: Hops");
        met.counts += u64::from(counts);
        met.ends += u64::from(ends);
        met.hops += u64::from(hops);
        let answered = counts || ends || hops;
        met.turned_away += u64::from(!answered);
        if answered {
            met.shown += u64::from(q.items.iter().any(|i| matches!(i, Item::Col(_))));
            let shows = debug.contains("shows: true");
            met.ends_shown += u64::from(shows);
            if let Node::Query { filter, .. } = &plan.0 {
                met.filtered += u64::from(filter.is_some());
                met.max_filtered_shown +=
                    u64::from(shows && debug.contains("max: true") && filter.is_some());
            }
            let kept: Vec<&Vec<Value>> = (rows.iter())
                .filter(|r| {
                    q.filter.as_ref().is_none_or(|f| {
                        model::keeps(&model::filter_conjuncts(f), r).unwrap_or(false)
                    })
                })
                .collect();
            met.no_row += u64::from(kept.is_empty());
            let nulls = (q.aggs.iter()).any(|a| match a.arg.as_ref().map(|x| x.kind()) {
                Some(K::Col(c)) => !kept.is_empty() && kept.iter().all(|r| r[*c] == Value::Null),
                _ => false,
            });
            met.all_nulls += u64::from(nulls);
            let on_n = |x: &E| matches!(x.kind(), K::Col(c) if *c == n_column);
            met.nocase += u64::from(
                q.keys.iter().any(on_n) || q.aggs.iter().any(|a| a.arg.as_ref().is_some_and(on_n)),
            );
        }
        for (factor, one_row) in [
            (Factor::Fixed(0), false),
            (Factor::Fixed(WALK_FACTOR), false),
            (Factor::Fixed(u64::MAX), false),
            (Factor::Measured, false),
            (Factor::Fixed(0), true),
        ] {
            let plan = sql::Plan(plan.0.clone(), crate::sql::plan::Explain::No);
            let was = exec::order::budget::set(one_row);
            let got = result(exec::run_with(&mut tx, plan, factor), &on_index);
            exec::order::budget::set(was);
            met.runs += 1;
            let context = format!("{on_index}, forced, {factor:?}, one row {one_row}");
            match (&mapped, &got) {
                (Ok(want), Ok(got)) => assert_eq!(got, want, "{context}"),
                // Another read than the map's (a fallback's scan) may meet a row whose `WHERE`
                // fails, where the scan fails too.
                (Ok(_), Err(f)) => {
                    assert!(scan_fails, "{context}: failed where the scan ran: {f:?}");
                    assert!(failures.contains(f), "{context}: {f:?}");
                    met.failed_where_the_map_ran += 1;
                }
                (Err(_), Err(f)) => assert!(failures.contains(f), "{context}: {f:?}"),
                (Err(_), Ok(_)) => met.ran_where_failed += 1,
            }
        }
    }
    eprintln!("group_oracle new reads: {met:?}");
    assert!(
        met.counts > 5 && met.ends > 50 && met.hops > 50 && met.turned_away > 200,
        "{met:?}"
    );
    assert!(
        met.shown > 80 && met.filtered > 10 && met.no_row > 10 && met.all_nulls > 4,
        "{met:?}"
    );
    assert!(
        met.nocase > 6 && met.ends_shown > 40 && met.max_filtered_shown > 4,
        "{met:?}"
    );
}
