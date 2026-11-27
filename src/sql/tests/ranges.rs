//! The ranges of an index (`docs/index-picking-plan.md`, sections 3 and 4, build step
//! 1): the functions of `plan/index.rs` called with no planner, on random sets of
//! conjuncts over tables of every type and both collations, indexes of one to three
//! columns in both forms of slots, and NULLs and values whose prefix is all zeros in
//! every column. Each walk's ranges are read with `index_range` and checked against the
//! evaluator over every row of `Tx::rows`:
//!
//! - **The ranges hold the rows the walk describes**: those whose index columns equal
//!   one of the points, and pass the bounds on the next, each by `is_true`.
//! - **No row is lost**: every row for which every conjunct is TRUE is in the ranges.
//! - **The conjuncts that leave the filter are answered**: each is TRUE for every row
//!   of the ranges.
//! - **No id comes twice**, and the ids are in the index's order.
//!
//! A column's conjuncts of points are met, and cut by its bounds
//! (`docs/sql-conditions-plan.md`, section 6), where the random `WHERE` holds several on
//! one column. A number column is compared with constants of the other number type too,
//! through their cuts. A TEXT column gets `LIKE` conjuncts (`docs/sql-functions-plan.md`,
//! section 10), whose stem's range holds every row the pattern matches: none is lost,
//! and a `LIKE` is never among the answered.

use std::cmp::Ordering;
use std::collections::BTreeSet;

use sqlparse::ast::Statement;

use super::support::{Sim, setup_tables};
use crate::model::tables::{Collations, Column, Index, Table, TableDef, Tx, Type, Value};
use crate::sql::exec::note::{self, Rule};
use crate::sql::expr::bind::{Binder, NoSubqueries};
use crate::sql::expr::eval::{Env, is_true};
use crate::sql::expr::{Bound, By, CompareOp};
use crate::sql::plan::index::{Limit, Walk, conjuncts, ranges, usable, walk};
use crate::sql::{Params, Span};
use crate::test_support::Rng;

/// The tables' columns: one of each type, TEXT in both collations.
const COLUMNS: [(&str, Type, Option<&str>); 6] = [
    ("i", Type::Integer, None),
    ("r", Type::Real, None),
    ("s", Type::Text, Some("binary")),
    ("n", Type::Text, Some("nocase")),
    ("x", Type::Blob, None),
    ("o", Type::Boolean, None),
];

/// A value of `ty` from a small set, with ties, edges, values whose prefix is all
/// zeros as a NULL's is (`i64::MIN`, the REAL of all one bits, `''`, an empty BLOB),
/// values whose first eight bytes are equal, and now and then NULL.
fn pick(rng: &mut Rng, ty: Type) -> Value {
    if rng.one_in(6) {
        return Value::Null;
    }
    fn one<T: Copy>(rng: &mut Rng, items: &[T]) -> T {
        items[rng.below(items.len() as u64) as usize]
    }
    match ty {
        Type::Integer => Value::Integer(one(
            rng,
            &[i64::MIN, i64::MIN + 1, -5, -1, 0, 1, 2, 7, i64::MAX],
        )),
        Type::Real => Value::Real(one(
            rng,
            &[
                f64::from_bits(u64::MAX),
                -f64::NAN,
                f64::NEG_INFINITY,
                -1.5,
                -0.0,
                0.0,
                2.5,
                f64::INFINITY,
                f64::NAN,
            ],
        )),
        Type::Text => Value::text(one(
            rng,
            &[
                "",
                "a",
                "A",
                "ab",
                "aB",
                "b",
                "B",
                "é",
                "abcdefghij",
                "ABCDEFGHik",
            ],
        )),
        Type::Blob => Value::blob(one(
            rng,
            &[
                &b""[..],
                &[0],
                &[0, 1],
                &[1],
                &[0xff],
                &[0xff, 0],
                &[1, 2, 3, 4, 5, 6, 7, 8, 9],
                &[1, 2, 3, 4, 5, 6, 7, 8],
            ],
        )),
        Type::Boolean => Value::Boolean(rng.one_in(2)),
    }
}

/// `where_text` bound as the `WHERE` of a query on `table`, with `params`, as the
/// planner binds it: for calling the functions of `plan/index.rs` with no planner.
#[track_caller]
fn bind_where(tx: &Tx<Sim>, table: &Table, where_text: &str, params: &Params) -> Bound {
    let text = format!("SELECT * FROM t WHERE {where_text}");
    let Ok(Statement::Query(query)) = sqlparse::parse(&text) else {
        panic!("{text}: not a query");
    };
    let selection = query.select.selection.as_ref().expect("a WHERE");
    let mut uses = params.uses();
    let mut binder = Binder::new(
        tx.db().collations(),
        table.columns(),
        "t",
        params,
        &mut uses,
        &NoSubqueries,
    );
    match binder.bind(selection) {
        Ok(typed) => *typed.bound,
        Err(err) => panic!("{text}: {err:?}"),
    }
}

fn table_columns() -> Vec<Column> {
    COLUMNS
        .iter()
        .map(|(name, ty, collation)| match collation {
            Some(c) => Column::new(*name, *ty).collate(*c),
            None => Column::new(*name, *ty),
        })
        .collect()
}

/// A random index of one to three distinct columns, in one of the forms of slots.
fn random_index(rng: &mut Rng, name: String) -> Index {
    let n = 1 + rng.below(3) as usize;
    let mut chosen: Vec<&str> = Vec::new();
    while chosen.len() < n {
        let c = COLUMNS[rng.below(COLUMNS.len() as u64) as usize].0;
        if !chosen.contains(&c) {
            chosen.push(c);
        }
    }
    let index = Index::new(name, &chosen);
    match rng.below(3) {
        0 => index.with_prefix(),
        1 => index.without_prefix(),
        _ => index,
    }
}

/// A `LIKE` pattern over the values' alphabet, with its escape if it has one: stems of
/// one character and more, none, and with no wildcard; a few match often.
fn like_pattern(rng: &mut Rng) -> (Value, Option<Value>) {
    const PATTERNS: [&str; 20] = [
        "a%",
        "A%",
        "ab%",
        "aB%",
        "a_%",
        "a",
        "ab",
        "abc%",
        "é%",
        "%b",
        "_",
        "b%",
        "B%",
        "abcdefghij%",
        "ABCDEFGH%",
        "%",
        "",
        "a%b",
        "A_",
        "b",
    ];
    if rng.one_in(8) {
        let pattern = ["a!%%", "a!_", "!%", "ab!!%"][rng.below(4) as usize];
        return (Value::text(pattern), Some(Value::text("!")));
    }
    let pattern = PATTERNS[rng.below(PATTERNS.len() as u64) as usize];
    (Value::text(pattern), None)
}

/// A `LIKE` of column `c`, its pattern (and escape) among `values`.
fn like_of(rng: &mut Rng, c: usize, values: &mut Vec<Value>, negated: bool) -> String {
    let (pattern, escape) = like_pattern(rng);
    values.push(pattern);
    let mut text = format!(
        "{} {}LIKE ?{}",
        COLUMNS[c].0,
        if negated { "NOT " } else { "" },
        values.len()
    );
    if let Some(escape) = escape {
        values.push(escape);
        text.push_str(&format!(" ESCAPE ?{}", values.len()));
    }
    text
}

/// A `WHERE` and its parameters: conjuncts on the index's columns that the walk can
/// take (points of `=`, `IS NULL` or `IN`, or one or two bounds of a comparison, `IS
/// NOT NULL` or `BETWEEN`), and others on any column, usable or not, in a random
/// order.
fn random_where(rng: &mut Rng, index: &[usize]) -> (String, Params) {
    let mut parts: Vec<String> = Vec::new();
    let mut values: Vec<Value> = Vec::new();
    // A constant for column `c`: of its type, or for a number of the other number type
    // one time in three.
    let constant = |rng: &mut Rng, c: usize, values: &mut Vec<Value>| {
        let ty = match COLUMNS[c].1 {
            Type::Integer if rng.one_in(3) => Type::Real,
            Type::Real if rng.one_in(3) => Type::Integer,
            ty => ty,
        };
        let mut v = pick(rng, ty);
        if v.is_null() && !rng.one_in(3) {
            v = pick(rng, ty);
        }
        values.push(v);
        format!("?{}", values.len())
    };
    let ops = ["<", "<=", ">", ">="];
    // A TEXT column's `LIKE` among the bounds, on its own too.
    if let Some(&c) = index.first()
        && COLUMNS[c].1 == Type::Text
        && rng.one_in(3)
    {
        parts.push(like_of(rng, c, &mut values, false));
    }
    let flipped = |op: &str| match op {
        "<" => ">",
        "<=" => ">=",
        ">" => "<",
        _ => "<=",
    };
    let written = |rng: &mut Rng, c: usize, op: &str, k: String| {
        let name = COLUMNS[c].0;
        if rng.one_in(3) {
            // The constant on the left, the operator reversed.
            format!("{k} {} {name}", flipped(op))
        } else {
            format!("{name} {op} {k}")
        }
    };
    // `IN` of zero to four elements, NULLs and ties among them.
    let in_list = |rng: &mut Rng, c: usize, values: &mut Vec<Value>| {
        let list: Vec<String> = (0..rng.below(5))
            .map(|_| {
                if rng.one_in(6) {
                    "NULL".to_string()
                } else {
                    constant(rng, c, values)
                }
            })
            .collect();
        format!("{} IN ({})", COLUMNS[c].0, list.join(", "))
    };
    for &c in index {
        let name = COLUMNS[c].0;
        match rng.below(5) {
            0 | 1 => match rng.below(6) {
                0 => parts.push(format!("{name} IS NULL")),
                1 | 2 => parts.push(in_list(rng, c, &mut values)),
                _ => {
                    let k = constant(rng, c, &mut values);
                    parts.push(written(rng, c, "=", k));
                }
            },
            2 | 3 => {
                for _ in 0..1 + rng.below(2) {
                    match rng.below(6) {
                        0 if COLUMNS[c].1 == Type::Text && rng.one_in(2) => {
                            parts.push(like_of(rng, c, &mut values, false))
                        }
                        0 => parts.push(format!("{name} IS NOT NULL")),
                        1 => {
                            let low = constant(rng, c, &mut values);
                            let high = constant(rng, c, &mut values);
                            parts.push(format!("{name} BETWEEN {low} AND {high}"));
                        }
                        _ => {
                            let op = ops[rng.below(4) as usize];
                            let k = constant(rng, c, &mut values);
                            parts.push(written(rng, c, op, k));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    for _ in 0..rng.below(3) {
        let c = rng.below(COLUMNS.len() as u64) as usize;
        let name = COLUMNS[c].0;
        let k = constant(rng, c, &mut values);
        let text = match rng.below(12) {
            0 => format!("{name} <> {k}"),
            1 => format!("NOT ({name} = {k})"),
            2 => format!("({name} = {k} OR {name} IS NULL)"),
            3 if COLUMNS[c].1 == Type::Text => format!("{name} COLLATE nocase = {k}"),
            4 if COLUMNS[c].1 == Type::Text => format!("{name} < {k} COLLATE binary"),
            5 => format!("{name} = NULL"),
            6 => format!("{name} NOT BETWEEN {k} AND {k}"),
            7 => format!("{name} NOT IN ({k})"),
            8 if COLUMNS[c].1 == Type::Text => {
                let other = constant(rng, c, &mut values);
                format!("{name} IN ({k}, {other} COLLATE nocase)")
            }
            9 => in_list(rng, c, &mut values),
            10 if COLUMNS[c].1 == Type::Text => {
                let other = constant(rng, c, &mut values);
                format!("{name} BETWEEN {k} AND {other} COLLATE nocase")
            }
            11 if COLUMNS[c].1 == Type::Text => match rng.below(3) {
                0 => like_of(rng, c, &mut values, true),
                1 => format!("{name} COLLATE nocase LIKE {k}"),
                _ => like_of(rng, c, &mut values, false),
            },
            _ => {
                let op = ops[rng.below(4) as usize];
                written(rng, c, op, k)
            }
        };
        parts.push(text);
    }
    if parts.is_empty() {
        parts.push("TRUE".into());
    }
    for i in (1..parts.len()).rev() {
        let j = rng.upto(i as u64) as usize;
        parts.swap(i, j);
    }
    (parts.join(" AND "), Params::positional(values))
}

/// The order of column `c` as a comparison takes it.
fn by(c: usize) -> By {
    By::Index(COLUMNS[c].2.map(str::to_string))
}

fn compare(op: CompareOp, c: usize, value: &Value) -> Bound {
    Bound::Compare {
        op,
        left: Box::new(Bound::Column(c)),
        right: Box::new(Bound::Const(value.clone())),
        by: by(c),
        span: Span::new(0, 0),
    }
}

fn is_null(c: usize, negated: bool) -> Bound {
    Bound::IsNull {
        operand: Box::new(Bound::Column(c)),
        negated,
    }
}

/// Whether `row` is one the walk describes, by the evaluator: its index columns equal
/// to one of the points of each column that has them, and the next within the bounds.
fn described(walk: &Walk, index: &[usize], row: &[Value], collations: &Collations) -> bool {
    let holds = |bound: Bound| is_true(&bound, row, &Env::plain(collations)).unwrap();
    for (points, &c) in walk.points.iter().zip(index) {
        let equal = |p: &Value| {
            if p.is_null() {
                holds(is_null(c, false))
            } else {
                holds(compare(CompareOp::Eq, c, p))
            }
        };
        if !points.iter().any(equal) {
            return false;
        }
    }
    let Some(&c) = index.get(walk.points.len()) else {
        return true;
    };
    let bound = |limit: &Limit, included: CompareOp, excluded: CompareOp| {
        if limit.value.is_null() {
            assert!(!limit.included, "a bound that holds NULL");
            holds(is_null(c, true))
        } else {
            let op = if limit.included { included } else { excluded };
            holds(compare(op, c, &limit.value))
        }
    };
    walk.lower
        .as_ref()
        .is_none_or(|l| bound(l, CompareOp::GtEq, CompareOp::Gt))
        && walk
            .upper
            .as_ref()
            .is_none_or(|u| bound(u, CompareOp::LtEq, CompareOp::Lt))
}

/// How two rows compare in the index on `index`: by its columns, then by row id.
fn index_order(
    index: &[usize],
    a: &(u64, Vec<Value>),
    b: &(u64, Vec<Value>),
    collations: &Collations,
) -> Ordering {
    for &c in index {
        let o = collations.compare(COLUMNS[c].2, &a.1[c], &b.1[c]).unwrap();
        if o != Ordering::Equal {
            return o;
        }
    }
    a.0.cmp(&b.0)
}

/// What the checks saw, so that the test can tell it reached each case.
#[derive(Debug, Default)]
struct Seen {
    walks: usize,
    none: usize,
    by_width: [usize; 3],
    prefixed: usize,
    plain: usize,
    points_and_bounds: usize,
    null_points: usize,
    both_bounds: usize,
    after_null: usize,
    left_in_filter: usize,
    several_ranges: usize,
    no_ranges: usize,
    numbers: usize,
    rows: usize,
    /// Walks with a `LIKE`'s bound, and with a bound beside a `LIKE`'s on its column.
    like_bounds: usize,
    like_and_other: usize,
    /// Walks that met a column's points with another conjunct of points or a bound
    /// (`docs/sql-conditions-plan.md`, section 6).
    met: usize,
}

fn check_index(
    tx: &Tx<Sim>,
    table: &Table,
    index: &Index,
    rng: &mut Rng,
    collations: &Collations,
    seen: &mut Seen,
) {
    let positions: Vec<usize> = index
        .columns()
        .iter()
        .map(|name| COLUMNS.iter().position(|c| c.0 == name).unwrap())
        .collect();
    let rows: Vec<(u64, Vec<Value>)> = tx.rows(table, 0).unwrap().map(Result::unwrap).collect();
    for _ in 0..60 {
        let (text, params) = random_where(rng, &positions);
        let conjuncts = conjuncts(bind_where(tx, table, &text, &params));
        let usable: Vec<_> = conjuncts
            .iter()
            .map(|c| usable(c, table.columns(), collations))
            .collect();
        note::rules();
        let Some(walk) = walk(index, table.columns(), &usable, collations) else {
            seen.none += 1;
            continue;
        };
        seen.met += usize::from(note::rules()[Rule::Met as usize] > 0);
        let what = format!("{text} with {params:?} on {index:?}: {walk:?}");
        let mut ids = Vec::new();
        let ranges = ranges(&walk);
        match ranges.len() {
            0 => seen.no_ranges += 1,
            1 => {}
            _ => seen.several_ranges += 1,
        }
        for range in ranges {
            let from = range.from.as_ref().map(Vec::as_slice);
            let to = range.to.as_ref().map(Vec::as_slice);
            for id in tx.index_range(table, index.name(), from, to).unwrap() {
                ids.push(id.unwrap());
            }
        }
        let found: BTreeSet<u64> = ids.iter().copied().collect();
        assert_eq!(found.len(), ids.len(), "an id twice: {what}");
        let row = |id: u64| rows.iter().find(|r| r.0 == id).unwrap();
        for pair in ids.windows(2) {
            let o = index_order(&positions, row(pair[0]), row(pair[1]), collations);
            assert_eq!(o, Ordering::Less, "not in the index's order: {what}");
        }
        let all_true = |values: &[Value]| {
            conjuncts
                .iter()
                .all(|c| is_true(c, values, &Env::plain(collations)).unwrap())
        };
        for (id, values) in &rows {
            assert_eq!(
                found.contains(id),
                described(&walk, &positions, values, collations),
                "row {id} {values:?}: {what}"
            );
            if all_true(values) {
                assert!(found.contains(id), "row {id} lost: {what}");
            }
            if found.contains(id) {
                for &i in &walk.answered {
                    let answered = is_true(&conjuncts[i], values, &Env::plain(collations)).unwrap();
                    assert!(answered, "row {id} fails {:?}: {what}", conjuncts[i]);
                }
            }
        }
        seen.walks += 1;
        seen.rows += ids.len();
        seen.by_width[positions.len() - 1] += 1;
        match index.has_prefix() {
            Some(true) => seen.prefixed += 1,
            _ => seen.plain += 1,
        }
        let bounded = walk.lower.is_some() || walk.upper.is_some();
        if !walk.points.is_empty() && bounded {
            seen.points_and_bounds += 1;
        }
        if walk.points.iter().flatten().any(Value::is_null) {
            seen.null_points += 1;
        }
        if walk.lower.is_some() && walk.upper.is_some() {
            seen.both_bounds += 1;
        }
        if walk.lower.as_ref().is_some_and(|l| l.value.is_null()) {
            seen.after_null += 1;
        }
        if walk.answered.len() < conjuncts.len() {
            seen.left_in_filter += 1;
        }
        if walk
            .answered
            .iter()
            .any(|&i| format!("{:?}", conjuncts[i]).contains("Numbers"))
        {
            seen.numbers += 1;
        }
        // A `LIKE` gives bounds and is never answered.
        for &i in &walk.answered {
            assert!(
                !matches!(conjuncts[i], Bound::Like { .. }),
                "a LIKE answered: {what}"
            );
        }
        let like_bound = usable.iter().zip(&conjuncts).any(|(u, c)| {
            matches!(c, Bound::Like { .. })
                && u.as_ref()
                    .is_some_and(|u| Some(&u.column) == positions.get(walk.points.len()))
        });
        if like_bound && (walk.lower.is_some() || walk.upper.is_some()) {
            seen.like_bounds += 1;
            if !walk.answered.is_empty() {
                seen.like_and_other += 1;
            }
        }
    }
}

#[test]
fn the_ranges_agree_with_the_evaluator() {
    let (_c, _magoi, db) = setup_tables("sql_ranges");
    let mut rng = Rng::new(301);
    let columns = table_columns();
    let mut tx = db.begin().unwrap();
    let collations = tx.db().collations().clone();
    let mut seen = Seen::default();
    for t in 0..6 {
        let indexes: Vec<Index> = (0..4)
            .map(|k| random_index(&mut rng, format!("ix{t}_{k}")))
            .collect();
        let table = tx
            .create_table(&TableDef {
                name: &format!("t{t}"),
                columns: &columns,
                indexes: &indexes,
            })
            .unwrap();
        for _ in 0..60 {
            let row: Vec<Value> = COLUMNS.iter().map(|c| pick(&mut rng, c.1)).collect();
            tx.insert(&table, &row).unwrap();
        }
        let table = tx.table(&format!("t{t}")).unwrap().unwrap();
        let indexes: Vec<Index> = table.indexes().cloned().collect();
        for index in &indexes {
            check_index(&tx, &table, index, &mut rng, &collations, &mut seen);
        }
    }
    eprintln!("ranges: {seen:?}");
    assert!(seen.walks > 800 && seen.rows > 3_000, "{seen:?}");
    assert!(seen.by_width.iter().all(|&n| n > 50), "{seen:?}");
    assert!(seen.prefixed > 100 && seen.plain > 100, "{seen:?}");
    assert!(
        seen.points_and_bounds > 50 && seen.null_points > 30,
        "{seen:?}"
    );
    assert!(seen.both_bounds > 50 && seen.after_null > 20, "{seen:?}");
    assert!(seen.left_in_filter > 100 && seen.none > 20, "{seen:?}");
    assert!(seen.several_ranges > 50 && seen.no_ranges > 20, "{seen:?}");
    assert!(seen.numbers > 100, "{seen:?}");
    assert!(
        seen.like_bounds > 50 && seen.like_and_other > 10,
        "{seen:?}"
    );
    assert!(seen.met > 30, "{seen:?}");
}
