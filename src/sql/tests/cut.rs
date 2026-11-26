//! The cut (`docs/index-picking-plan.md`, section 5, build step 1): a constant of the
//! other number type turned into a place in the order of the column's type. For every
//! value `x` of the column's type and each of `=`, `<`, `<=`, `>`, `>=`, `x` is inside
//! the bounds the cut gives, in the column's own order, exactly when the evaluator says
//! `x op k` is TRUE: over the edges of `compare::integer_against_real_is_a_total_order`
//! and each one's neighbours on both sides, for an INTEGER column against REALs and a
//! REAL column against INTEGERs; first on values in memory, then through
//! `index_range` on an INTEGER index and a REAL one, each in both forms of slots.

use std::cmp::Ordering;
use std::collections::BTreeSet;

use super::compare::{Number, edges};
use super::support::setup_tables;
use crate::model::tables::{Collations, Column, Index, TableDef, Type, Value};
use crate::sql::Span;
use crate::sql::expr::eval::{Env, is_true};
use crate::sql::expr::{Bound, By, CompareOp};
use crate::sql::plan::index::{Cut, Gives, Limit, Usable, gives, ranges, walk};

const OPS: [CompareOp; 5] = [
    CompareOp::Eq,
    CompareOp::Lt,
    CompareOp::LtEq,
    CompareOp::Gt,
    CompareOp::GtEq,
];

/// The INTEGERs of the edges, the whole REALs among them, and each one's neighbours.
fn integers() -> Vec<i64> {
    let mut out = BTreeSet::new();
    for n in edges() {
        let i = match n {
            Number::I(i) => i,
            Number::R(r) if r.is_finite() && r == r.trunc() && r.abs() < 9.3e18 => r as i64,
            Number::R(_) => continue,
        };
        for d in -2..=2 {
            if let Some(near) = i.checked_add(d) {
                out.insert(near);
            }
        }
    }
    out.into_iter().collect()
}

/// The REALs of the edges, the INTEGERs among them as REALs, and each one's neighbours.
fn reals() -> Vec<f64> {
    let mut out = Vec::new();
    for n in edges() {
        let r = match n {
            Number::I(i) => i as f64,
            Number::R(r) => r,
        };
        out.extend([r, r.next_up(), r.next_down()]);
        if r.is_finite() {
            out.extend([r.next_up().next_up(), r.next_down().next_down()]);
        }
    }
    out.sort_by(f64::total_cmp);
    out.dedup_by(|a, b| a.to_bits() == b.to_bits());
    out
}

/// How two values of one number type compare in the column's own order.
fn own(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Integer(a), Value::Integer(b)) => a.cmp(b),
        (Value::Real(a), Value::Real(b)) => a.total_cmp(b),
        other => panic!("{other:?}"),
    }
}

/// Whether `x` is inside what `gives` says, in the column's own order.
fn inside(gives: &Gives, x: &Value) -> bool {
    let above = |l: &Limit| match own(x, &l.value) {
        Ordering::Equal => l.included,
        o => o == Ordering::Greater,
    };
    let below = |l: &Limit| match own(x, &l.value) {
        Ordering::Equal => l.included,
        o => o == Ordering::Less,
    };
    match gives {
        Gives::Points(points) => points.iter().any(|p| own(x, p) == Ordering::Equal),
        Gives::Lower(l) => above(l),
        Gives::Upper(l) => below(l),
        Gives::Both(l, h) => above(l) && below(h),
        Gives::Row(_) | Gives::RowBetween(_) | Gives::RowPoints(_) => {
            unreachable!("one column compared with one value gives no row bound or row points")
        }
    }
}

/// `left op right`, compared as numbers.
fn compare(op: CompareOp, left: Bound, right: Value) -> Bound {
    Bound::Compare {
        op,
        left: Box::new(left),
        right: Box::new(Bound::Const(right)),
        by: By::Numbers,
        span: Span::new(0, 0),
    }
}

/// For each column type, the column's values and the other type's constants.
fn pairs() -> [(Type, Vec<Value>, Vec<Value>); 2] {
    let ints: Vec<Value> = integers().into_iter().map(Value::Integer).collect();
    let reals: Vec<Value> = reals().into_iter().map(Value::Real).collect();
    [
        (Type::Integer, ints.clone(), reals.clone()),
        (Type::Real, reals, ints),
    ]
}

#[test]
fn the_cut_gives_what_the_evaluator_gives() {
    let collations = Collations::new();
    let mut checked = 0;
    for (ty, xs, ks) in pairs() {
        for k in &ks {
            let cut = Cut::of(ty, k).unwrap();
            for op in OPS {
                let got = gives(op, cut.clone()).unwrap();
                for x in &xs {
                    let want = is_true(
                        &compare(op, Bound::Const(x.clone()), k.clone()),
                        &[],
                        &Env::plain(&collations),
                    )
                    .unwrap();
                    assert_eq!(
                        inside(&got, x),
                        want,
                        "{x:?} {op:?} {k:?}: {cut:?}, {got:?}"
                    );
                    checked += 1;
                }
            }
        }
    }
    assert!(checked > 15_000, "{checked}");
}

/// A constant of the column's own type is `At` itself, and the cuts at the edges are
/// those of section 5's tables.
#[test]
fn the_cuts_at_the_edges() {
    let int = Value::Integer;
    let real = Value::Real;
    let cases = [
        (Type::Integer, int(5), Cut::At(int(5))),
        (Type::Real, real(-0.0), Cut::At(real(-0.0))),
        (Type::Integer, real(f64::NAN), Cut::After(int(i64::MAX))),
        (
            Type::Integer,
            real(f64::INFINITY),
            Cut::After(int(i64::MAX)),
        ),
        (
            Type::Integer,
            real(9_223_372_036_854_775_808.0),
            Cut::After(int(i64::MAX)),
        ),
        (Type::Integer, real(-f64::NAN), Cut::Before(int(i64::MIN))),
        (
            Type::Integer,
            real(f64::NEG_INFINITY),
            Cut::Before(int(i64::MIN)),
        ),
        (
            Type::Integer,
            real(-9_223_372_036_854_775_808.0),
            Cut::At(int(i64::MIN)),
        ),
        (Type::Integer, real(-0.0), Cut::Before(int(0))),
        (Type::Integer, real(0.0), Cut::At(int(0))),
        (Type::Integer, real(1.5), Cut::After(int(1))),
        (Type::Integer, real(0.5), Cut::After(int(0))),
        (Type::Integer, real(-0.5), Cut::Before(int(0))),
        (Type::Integer, real(-1.5), Cut::Before(int(-1))),
        (Type::Real, int(0), Cut::At(real(0.0))),
        (Type::Real, int(-1), Cut::At(real(-1.0))),
        (
            Type::Real,
            int((1 << 53) + 1),
            Cut::After(real((1u64 << 53) as f64)),
        ),
        (
            Type::Real,
            int(i64::MAX),
            Cut::Before(real(9_223_372_036_854_775_808.0)),
        ),
        (
            Type::Real,
            int(i64::MIN),
            Cut::At(real(-9_223_372_036_854_775_808.0)),
        ),
    ];
    for (ty, k, want) in cases {
        assert_eq!(Cut::of(ty, &k), Some(want), "{ty:?} {k:?}");
    }
    // The zero is the positive one, which `Value`'s equality tells apart by its bits.
    assert_ne!(Cut::of(Type::Real, &int(0)), Some(Cut::At(real(-0.0))));
    assert_eq!(Cut::of(Type::Text, &int(1)), None);
    assert_eq!(Cut::of(Type::Integer, &Value::text("1")), None);
}

#[test]
fn the_cut_through_an_index() {
    let (_c, _magoi, db) = setup_tables("sql_cut_index");
    let columns = [
        Column::new("i", Type::Integer),
        Column::new("r", Type::Real),
    ];
    let indexes = [
        Index::new("ix_i", &["i"]),
        Index::new("ix_r", &["r"]),
        Index::new("ix_i_plain", &["i"]).without_prefix(),
        Index::new("ix_r_plain", &["r"]).without_prefix(),
    ];
    let mut tx = db.begin().unwrap();
    let table = tx
        .create_table(&TableDef {
            name: "n",
            columns: &columns,
            indexes: &indexes,
        })
        .unwrap();
    let [(_, ints, _), (_, reals, _)] = pairs();
    for _ in 0..3 {
        tx.insert(&table, &[Value::Null, Value::Null]).unwrap();
    }
    for x in &ints {
        tx.insert(&table, &[x.clone(), Value::Null]).unwrap();
    }
    for x in &reals {
        tx.insert(&table, &[Value::Null, x.clone()]).unwrap();
    }
    let rows: Vec<(u64, Vec<Value>)> = tx.rows(&table, 0).unwrap().map(Result::unwrap).collect();
    let collations = tx.db().collations().clone();
    let mut checked = 0;
    for (column, (ty, _, ks)) in pairs().into_iter().enumerate() {
        let name = table.columns()[column].name().to_string();
        for index in [format!("ix_{name}"), format!("ix_{name}_plain")] {
            let index = table.indexes().find(|ix| ix.name() == index).unwrap();
            for k in &ks {
                for op in OPS {
                    let usable = Usable {
                        column,
                        gives: gives(op, Cut::of(ty, k).unwrap()).unwrap(),
                        leaves: true,
                    };
                    let walk = walk(index, table.columns(), &[Some(usable)], &collations).unwrap();
                    let mut by_index = Vec::new();
                    for range in ranges(&walk) {
                        let from = range.from.as_ref().map(Vec::as_slice);
                        let to = range.to.as_ref().map(Vec::as_slice);
                        for id in tx.index_range(&table, index.name(), from, to).unwrap() {
                            by_index.push(id.unwrap());
                        }
                    }
                    by_index.sort_unstable();
                    let conjunct = compare(op, Bound::Column(column), k.clone());
                    let want: Vec<u64> = rows
                        .iter()
                        .filter(|(_, values)| {
                            is_true(&conjunct, values, &Env::plain(&collations)).unwrap()
                        })
                        .map(|(id, _)| *id)
                        .collect();
                    assert_eq!(by_index, want, "{} {op:?} {k:?} in {}", name, index.name());
                    checked += 1;
                }
            }
        }
    }
    assert!(checked > 800, "{checked}");
}
