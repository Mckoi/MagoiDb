//! `CAST` (`docs/sql-expressions-plan.md`, section 8), what the script files of
//! `sqltests/cast/` cannot hold: over random values, a REAL cast to TEXT and back is
//! the same REAL, and its text is one the dialect reads as that REAL; an INTEGER cast
//! to TEXT and back is the same INTEGER.

use sqlparse::Span;
use sqlparse::ast::{ExprKind, SelectItem, Statement, UnaryOp};

use crate::model::tables::{Type, Value};
use crate::sql::expr::cast;
use crate::test_support::Rng;

/// The dialect's reading of `text` as a literal: a REAL, or the negation of one.
fn literal(text: &str) -> f64 {
    let Statement::Query(query) = sqlparse::parse(&format!("SELECT {text} FROM t")).unwrap() else {
        panic!("not a query: {text}");
    };
    let SelectItem::Expr { expr, .. } = &query.select.projection[0] else {
        panic!("not an expression: {text}");
    };
    match &expr.kind {
        ExprKind::Decimal(f) => *f,
        ExprKind::Unary {
            op: UnaryOp::Negate,
            operand,
        } => match operand.kind {
            ExprKind::Decimal(f) => -f,
            ref other => panic!("{text}: {other:?}"),
        },
        other => panic!("{text}: {other:?}"),
    }
}

#[test]
fn a_real_reads_back_from_its_text() {
    let span = Span::new(0, 0);
    let mut rng = Rng::new(99);
    let mut values: Vec<f64> = (0..20_000).map(|_| f64::from_bits(rng.next())).collect();
    values.extend([
        0.0,
        -0.0,
        1.0,
        0.1,
        1e300,
        1e-7,
        1e16,
        1.5e16,
        123456789012345680.0,
        f64::MAX,
        f64::MIN_POSITIVE,
        5e-324,
        -5e-324,
        9_007_199_254_740_993.0,
    ]);
    for _ in 0..2000 {
        let i = rng.next() as i64 >> rng.below(64);
        values.push(i as f64);
        values.push(i as f64 / 1000.0);
    }
    let mut read = 0;
    for r in values {
        let text = match cast::value(&Value::Real(r), Type::Text, span).unwrap() {
            Value::Text(text) => text,
            other => panic!("{other:?}"),
        };
        if !r.is_finite() {
            assert!(["NaN", "inf", "-inf"].contains(&text.as_str()), "{text}");
            assert!(cast::value(&Value::text(text.as_str()), Type::Real, span).is_err());
            continue;
        }
        assert!(text.contains(['.', 'e']), "{text}");
        let back = cast::value(&Value::text(text.as_str()), Type::Real, span).unwrap();
        assert_eq!(back, Value::Real(r), "{text}");
        assert_eq!(literal(&text).to_bits(), r.to_bits(), "{text}");
        read += 1;
    }
    assert!(read > 20_000, "{read}");
}

#[test]
fn an_integer_reads_back_from_its_text() {
    let span = Span::new(0, 0);
    let mut rng = Rng::new(100);
    let mut values: Vec<i64> = (0..5000)
        .map(|_| rng.next() as i64 >> rng.below(64))
        .collect();
    values.extend([0, -1, 1, i64::MIN, i64::MAX]);
    for i in values {
        let text = cast::value(&Value::Integer(i), Type::Text, span).unwrap();
        let back = cast::value(&text, Type::Integer, span).unwrap();
        assert_eq!(back, Value::Integer(i), "{text:?}");
    }
}
