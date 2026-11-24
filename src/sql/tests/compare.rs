//! Comparison (`docs/sql-expressions-plan.md`, section 6), what the script files of
//! `sqltests/compare/` cannot hold: each comparison of a column with a value, run by a
//! scan of a table with no index, gives the rows an index of `tables` on the column of
//! its twin gives for the same bound, read with `index_range`, over random values of
//! every type and both collations; and an INTEGER against a REAL keeps `=` transitive
//! and the order total.

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::ops::Bound;

use super::support::{assert_name, at, query, query_with, run, run_committed, setup_tables};
use crate::model::tables::{Collations, Column, Db, Index, TableDef, Type, Value};
use crate::sql::expr::eval::integer_against_real;
use crate::sql::{NameError, Params};
use crate::test_support::Rng;

/// A value of `ty` from a small set, with ties, edges and NULLs.
fn pick(rng: &mut Rng, ty: Type) -> Value {
    if rng.one_in(8) {
        return Value::Null;
    }
    match ty {
        Type::Integer => {
            Value::Integer([i64::MIN, -5, -1, 0, 1, 2, 7, i64::MAX][rng.below(8) as usize])
        }
        Type::Real => Value::Real(
            [
                f64::NAN,
                -f64::NAN,
                f64::INFINITY,
                f64::NEG_INFINITY,
                0.0,
                -0.0,
                -1.5,
                2.5,
                1e300,
            ][rng.below(9) as usize],
        ),
        Type::Text => Value::text(["", "a", "A", "ab", "aB", "b", "B", "é"][rng.below(8) as usize]),
        Type::Blob => {
            Value::blob([&b""[..], &[0], &[0, 1], &[1], &[0xff], &[0xff, 0]][rng.below(6) as usize])
        }
        Type::Boolean => Value::Boolean(rng.one_in(2)),
    }
}

#[test]
fn comparisons_give_what_the_index_gives() {
    let (_c, _magoi, db) = setup_tables("sql_compare_index");
    let columns = [
        Column::new("id", Type::Integer),
        Column::new("i", Type::Integer),
        Column::new("r", Type::Real),
        Column::new("s", Type::Text),
        Column::new("n", Type::Text).collate("nocase"),
        Column::new("x", Type::Blob),
        Column::new("o", Type::Boolean),
    ];
    let names = ["i", "r", "s", "n", "x", "o"];
    let indexes: Vec<Index> = names
        .iter()
        .map(|c| Index::new(format!("ix_{c}"), &[*c]))
        .collect();
    let mut tx = db.begin().unwrap();
    let table = tx
        .create_table(&TableDef {
            name: "t",
            columns: &columns,
            indexes: &indexes,
        })
        .unwrap();
    // Its twin, with no index, which the queries read by a scan.
    let twin = tx
        .create_table(&TableDef {
            name: "u",
            columns: &columns,
            indexes: &[] as &[Index],
        })
        .unwrap();
    let mut rng = Rng::new(97);
    // The value of `id` of each row of `t`, by its row id.
    let mut ids = std::collections::BTreeMap::new();
    for id in 0..60 {
        let mut row = vec![Value::Integer(id)];
        row.extend(columns[1..].iter().map(|c| pick(&mut rng, c.ty())));
        let row_id = tx.insert(&table, &row).unwrap();
        tx.insert(&twin, &row).unwrap();
        ids.insert(row_id, Value::Integer(id));
    }
    let null = [Value::Null];
    let mut checked = 0;
    for (position, name) in names.iter().enumerate() {
        let ty = columns[position + 1].ty();
        for _ in 0..12 {
            let v = pick(&mut rng, ty);
            if v.is_null() {
                continue;
            }
            let key = [v.clone()];
            let ranges: [Range; 5] = [
                ("=", Bound::Included(&key), Bound::Included(&key)),
                ("<", Bound::Excluded(&null), Bound::Excluded(&key)),
                ("<=", Bound::Excluded(&null), Bound::Included(&key)),
                (">", Bound::Excluded(&key), Bound::Unbounded),
                (">=", Bound::Included(&key), Bound::Unbounded),
            ];
            for (op, from, to) in ranges {
                let text = format!("SELECT id FROM u WHERE {name} {op} ?");
                let params = Params::positional([v.clone()]);
                let by_query: BTreeSet<i64> = query_with(&mut tx, &text, &params)
                    .into_iter()
                    .map(|row| as_int(&row[0]))
                    .collect();
                let by_index: BTreeSet<i64> = tx
                    .index_range(&table, &format!("ix_{name}"), from, to)
                    .unwrap()
                    .map(|row| as_int(&ids[&row.unwrap()]))
                    .collect();
                assert_eq!(by_query, by_index, "{text} with {v:?}");
                checked += 1;
            }
        }
    }
    assert!(checked > 200, "{checked}");
}

/// An operator, and the bounds of `index_range` that give its rows.
type Range<'a> = (&'a str, Bound<&'a [Value]>, Bound<&'a [Value]>);

/// A column's collation that the handle lacks is `NoCollation`, at the comparison; a
/// written one, at its name. The column still reads where nothing compares it.
#[test]
fn a_collation_the_handle_lacks() {
    let (_c, _magoi, db) = setup_tables("sql_compare_lacks");
    run_committed(&db, "CREATE TABLE t (n TEXT COLLATE nocase)").unwrap();
    let lacking = Collations::new().without("nocase");
    let lacking = Db::with_collations(db.partition(), lacking).unwrap();
    let mut tx = lacking.begin().unwrap();
    let text = "SELECT n FROM t WHERE n = 'a'";
    let span = at(text, "n = 'a'");
    assert_name(run(&mut tx, text), NameError::NoCollation, "nocase", span);
    let text = "SELECT n FROM t WHERE n COLLATE nocase = 'a'";
    let span = at(text, "nocase");
    assert_name(run(&mut tx, text), NameError::NoCollation, "nocase", span);
    assert!(query(&mut tx, "SELECT n FROM t WHERE n IS NULL").is_empty());
}

fn as_int(value: &Value) -> i64 {
    match value {
        Value::Integer(i) => *i,
        other => panic!("{other:?}"),
    }
}

/// A number of either type.
#[derive(Debug, Clone, Copy)]
pub(super) enum Number {
    I(i64),
    R(f64),
}

/// The edges of the order of INTEGERs and REALs: 2^53, the ends of `i64`, the zeros,
/// the NaNs and the infinities.
pub(super) fn edges() -> Vec<Number> {
    let two_53 = 1i64 << 53;
    vec![
        Number::I(two_53),
        Number::I(two_53 + 1),
        Number::I(two_53 - 1),
        Number::R(two_53 as f64),
        Number::R((two_53 + 2) as f64),
        Number::I(i64::MAX),
        Number::I(i64::MAX - 1),
        Number::R(9_223_372_036_854_775_808.0),
        Number::R(9_223_372_036_854_774_784.0),
        Number::I(9_223_372_036_854_774_784),
        Number::I(i64::MIN),
        Number::I(i64::MIN + 1),
        Number::R(-9_223_372_036_854_775_808.0),
        Number::R(-9_223_372_036_854_777_856.0),
        Number::I(0),
        Number::R(0.0),
        Number::R(-0.0),
        Number::I(-1),
        Number::R(-0.5),
        Number::R(0.5),
        Number::R(f64::NAN),
        Number::R(-f64::NAN),
        Number::R(f64::INFINITY),
        Number::R(f64::NEG_INFINITY),
        Number::R(f64::MIN_POSITIVE),
        Number::R(-f64::MIN_POSITIVE),
        Number::I(1),
        Number::R(1.0),
    ]
}

/// The order the layer compares two numbers by: each type's own, and
/// `integer_against_real` across.
fn order(a: Number, b: Number) -> Ordering {
    match (a, b) {
        (Number::I(a), Number::I(b)) => a.cmp(&b),
        (Number::R(a), Number::R(b)) => a.total_cmp(&b),
        (Number::I(a), Number::R(b)) => integer_against_real(a, b),
        (Number::R(a), Number::I(b)) => integer_against_real(b, a).reverse(),
    }
}

/// Over INTEGERs and REALs at 2^53, the ends of `i64`, the zeros and NaNs, the order
/// is total: antisymmetric, `=` transitive and `<` transitive; and it agrees with
/// exact arithmetic where both are numbers.
#[test]
fn integer_against_real_is_a_total_order() {
    let two_53 = 1i64 << 53;
    let mut numbers = edges();
    let mut rng = Rng::new(98);
    for _ in 0..40 {
        let i = rng.next() as i64 >> rng.below(64);
        numbers.push(Number::I(i));
        numbers.push(Number::R(i as f64));
        numbers.push(Number::R(f64::from_bits(rng.next())));
    }
    for &a in &numbers {
        assert_eq!(order(a, a), Ordering::Equal, "{a:?}");
        for &b in &numbers {
            assert_eq!(order(a, b), order(b, a).reverse(), "{a:?} {b:?}");
            for &c in &numbers {
                let (ab, bc) = (order(a, b), order(b, c));
                if ab == bc || bc == Ordering::Equal {
                    assert_eq!(order(a, c), ab, "{a:?} {b:?} {c:?}");
                } else if ab == Ordering::Equal {
                    assert_eq!(order(a, c), bc, "{a:?} {b:?} {c:?}");
                }
            }
        }
    }
    // Exactly, never by converting: 2^53 + 1 is above the REAL 2^53, which it would
    // equal as a REAL; `i64::MAX` is below 2^63, which it would equal.
    assert_eq!(
        order(Number::I(two_53 + 1), Number::R(two_53 as f64)),
        Ordering::Greater
    );
    assert_eq!(
        order(Number::I(i64::MAX), Number::R(9_223_372_036_854_775_808.0)),
        Ordering::Less
    );
    assert_eq!(
        order(Number::I(i64::MIN), Number::R(-9_223_372_036_854_775_808.0)),
        Ordering::Equal
    );
    assert_eq!(order(Number::I(0), Number::R(-0.0)), Ordering::Greater);
    assert_eq!(order(Number::I(0), Number::R(0.0)), Ordering::Equal);
}
