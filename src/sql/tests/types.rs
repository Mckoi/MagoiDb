//! Types (`docs/sql-expressions-plan.md`, section 4): every row of the table of forms,
//! for every type of each operand, the untyped NULL among them, against a rule written
//! here from the table: accepted with its result type, or `Error::Type` with its
//! `what`, the types found and its span.

use super::support::{Sim, setup_tables};
use crate::model::tables::{Tx, Type};
use crate::sql::{self, Error, Params};

/// The operands: a column of each type of the table `t`, and the untyped NULL.
const OPERANDS: [(&str, Option<Type>); 6] = [
    ("i", Some(Type::Integer)),
    ("r", Some(Type::Real)),
    ("t", Some(Type::Text)),
    ("b", Some(Type::Blob)),
    ("o", Some(Type::Boolean)),
    ("NULL", None),
];

/// What a form gives: its result type, or the error's `what`, the types found, and
/// the text its span covers.
#[derive(Debug, PartialEq)]
enum Want {
    Ok(Option<Type>),
    Type(&'static str, Vec<Option<Type>>, String),
}

/// Plans `SELECT <expr> FROM t` (or `SELECT i FROM t WHERE <expr>`) on the empty
/// table and gives what it gives, in the terms of `Want`.
fn got(tx: &mut Tx<Sim>, text: &str, expr: &str) -> Want {
    let prepared = sql::prepare(text).unwrap();
    match sql::execute(tx, &prepared, &Params::new()) {
        Ok(result) if text.contains(" WHERE ") => {
            assert!(result.is_empty());
            Want::Ok(Some(Type::Boolean))
        }
        Ok(result) => Want::Ok(result.types()[0]),
        Err(Error::Type { what, found, span }) => {
            let start = text.rfind(expr).unwrap();
            assert!(
                span.start >= start && span.end <= start + expr.len(),
                "{text}"
            );
            Want::Type(what, found, text[span.start..span.end].to_string())
        }
        Err(err) => panic!("{text}: {err:?}"),
    }
}

fn comparable(a: Option<Type>, b: Option<Type>) -> bool {
    match (a, b) {
        (None, _) | (_, None) => true,
        (Some(a), Some(b)) => {
            a == b
                || matches!(
                    (a, b),
                    (Type::Integer, Type::Real) | (Type::Real, Type::Integer)
                )
        }
    }
}

fn boolean_or_null(t: Option<Type>) -> bool {
    matches!(t, None | Some(Type::Boolean))
}

fn number_or_null(t: Option<Type>) -> bool {
    matches!(t, None | Some(Type::Integer | Type::Real))
}

#[test]
fn every_form_for_every_type() {
    let (_c, _magoi, db) = setup_tables("sql_types");
    let mut tx = db.begin().unwrap();
    let create = "CREATE TABLE t (i INTEGER, r REAL, t TEXT, b BLOB, o BOOLEAN)";
    sql::execute(&mut tx, &sql::prepare(create).unwrap(), &Params::new()).unwrap();
    let mut checked = 0;
    let mut check = |tx: &mut Tx<Sim>, expr: String, want: Want| {
        let text = format!("SELECT {expr} FROM t");
        assert_eq!(got(tx, &text, &expr), want, "{text}");
        checked += 1;
    };
    for (x, tx_) in OPERANDS {
        // One operand.
        let want = if boolean_or_null(tx_) {
            Want::Ok(Some(Type::Boolean))
        } else {
            Want::Type("`NOT` takes a BOOLEAN", vec![tx_], x.to_string())
        };
        check(&mut tx, format!("NOT {x}"), want);
        let want = if number_or_null(tx_) {
            Want::Ok(tx_)
        } else {
            Want::Type("`-` takes a number", vec![tx_], x.to_string())
        };
        check(&mut tx, format!("- {x}"), want);
        for form in ["IS NULL", "IS NOT NULL"] {
            check(
                &mut tx,
                format!("{x} {form}"),
                Want::Ok(Some(Type::Boolean)),
            );
        }
        for form in ["IS TRUE", "IS NOT TRUE", "IS FALSE", "IS NOT FALSE"] {
            let want = if boolean_or_null(tx_) {
                Want::Ok(Some(Type::Boolean))
            } else {
                let what = "`IS TRUE` and `IS FALSE` take a BOOLEAN";
                Want::Type(what, vec![tx_], x.to_string())
            };
            check(&mut tx, format!("{x} {form}"), want);
        }
        let want = if matches!(tx_, None | Some(Type::Text)) {
            Want::Ok(Some(Type::Text))
        } else {
            Want::Type("`COLLATE` takes TEXT", vec![tx_], x.to_string())
        };
        check(&mut tx, format!("{x} COLLATE nocase"), want);
        for (name, to) in [
            ("INTEGER", Type::Integer),
            ("REAL", Type::Real),
            ("TEXT", Type::Text),
            ("BLOB", Type::Blob),
            ("BOOLEAN", Type::Boolean),
        ] {
            let refused = matches!(
                (tx_, to),
                (Some(Type::Integer | Type::Real | Type::Boolean), Type::Blob)
                    | (Some(Type::Blob), Type::Integer | Type::Real | Type::Boolean)
                    | (Some(Type::Boolean), Type::Real)
            );
            let want = if refused {
                let from = match tx_ {
                    Some(Type::Integer) => "INTEGER",
                    Some(Type::Real) => "REAL",
                    Some(Type::Blob) => "BLOB",
                    _ => "BOOLEAN",
                };
                let what = cast_what(from, name);
                Want::Type(what, vec![tx_], x.to_string())
            } else {
                Want::Ok(Some(to))
            };
            check(&mut tx, format!("CAST({x} AS {name})"), want);
        }
        // `WHERE`.
        let text = format!("SELECT i FROM t WHERE {x}");
        let want = if boolean_or_null(tx_) {
            Want::Ok(Some(Type::Boolean))
        } else {
            Want::Type("`WHERE` takes a BOOLEAN", vec![tx_], x.to_string())
        };
        assert_eq!(got(&mut tx, &text, x), want, "{text}");

        // Two operands.
        for (y, ty) in OPERANDS {
            for op in ["=", "<>", "<", "<=", ">", ">="] {
                let expr = format!("{x} {op} {y}");
                let want = if comparable(tx_, ty) {
                    Want::Ok(Some(Type::Boolean))
                } else {
                    Want::Type(compare_what(op), vec![tx_, ty], expr.clone())
                };
                check(&mut tx, expr, want);
            }
            for op in ["AND", "OR"] {
                let what = if op == "AND" {
                    "`AND` takes BOOLEANs"
                } else {
                    "`OR` takes BOOLEANs"
                };
                let want = if !boolean_or_null(tx_) {
                    Want::Type(what, vec![tx_], x.to_string())
                } else if !boolean_or_null(ty) {
                    Want::Type(what, vec![ty], y.to_string())
                } else {
                    Want::Ok(Some(Type::Boolean))
                };
                check(&mut tx, format!("{x} {op} {y}"), want);
            }
            for op in ["+", "-", "*", "/"] {
                let what = match op {
                    "+" => "`+` takes two numbers",
                    "-" => "`-` takes two numbers",
                    "*" => "`*` takes two numbers",
                    _ => "`/` takes two numbers",
                };
                let want = if !number_or_null(tx_) {
                    Want::Type(what, vec![tx_], x.to_string())
                } else if !number_or_null(ty) {
                    Want::Type(what, vec![ty], y.to_string())
                } else if tx_ == Some(Type::Real) || ty == Some(Type::Real) {
                    Want::Ok(Some(Type::Real))
                } else {
                    Want::Ok(tx_.or(ty))
                };
                check(&mut tx, format!("{x} {op} {y}"), want);
            }
            // `IN` with one element, and with two: the operand against each.
            let expr = format!("{x} IN ({y})");
            let want = if comparable(tx_, ty) {
                Want::Ok(Some(Type::Boolean))
            } else {
                Want::Type("`IN` takes values of one type", vec![tx_, ty], expr.clone())
            };
            check(&mut tx, expr, want);
            // `BETWEEN`, the operand against each bound in turn.
            for (z, tz) in OPERANDS {
                let expr = format!("{x} NOT BETWEEN {y} AND {z}");
                let what = "`BETWEEN` takes values of one type";
                let want = if !comparable(tx_, ty) {
                    Want::Type(what, vec![tx_, ty], expr.clone())
                } else if !comparable(tx_, tz) {
                    Want::Type(what, vec![tx_, tz], expr.clone())
                } else {
                    Want::Ok(Some(Type::Boolean))
                };
                check(&mut tx, expr, want);
                let expr = format!("{x} IN ({y}, {z})");
                let what = "`IN` takes values of one type";
                let want = if !comparable(tx_, ty) {
                    Want::Type(what, vec![tx_, ty], expr.clone())
                } else if !comparable(tx_, tz) {
                    Want::Type(what, vec![tx_, tz], expr.clone())
                } else {
                    Want::Ok(Some(Type::Boolean))
                };
                check(&mut tx, expr, want);
            }
        }
    }
    // Six operands: 14 forms of one (and `WHERE`), 13 of two, 2 of three.
    assert_eq!(checked, 6 * 14 + 36 * 13 + 216 * 2);
}

fn compare_what(op: &str) -> &'static str {
    match op {
        "=" => "`=` takes two values of one type",
        "<>" => "`<>` takes two values of one type",
        "<" => "`<` takes two values of one type",
        "<=" => "`<=` takes two values of one type",
        ">" => "`>` takes two values of one type",
        _ => "`>=` takes two values of one type",
    }
}

fn cast_what(from: &str, to: &str) -> &'static str {
    match (from, to) {
        ("INTEGER", "BLOB") => "a cast of INTEGER to BLOB",
        ("REAL", "BLOB") => "a cast of REAL to BLOB",
        ("BOOLEAN", "BLOB") => "a cast of BOOLEAN to BLOB",
        ("BLOB", "INTEGER") => "a cast of BLOB to INTEGER",
        ("BLOB", "REAL") => "a cast of BLOB to REAL",
        ("BLOB", "BOOLEAN") => "a cast of BLOB to BOOLEAN",
        ("BOOLEAN", "REAL") => "a cast of BOOLEAN to REAL",
        other => panic!("not a type error: {other:?}"),
    }
}

/// What a function takes at an argument, by the plan's section 4, written apart from
/// the layer's table: `None` for an argument checked against the others (`coalesce`,
/// `nullif`).
fn function_takes(name: &str, i: usize) -> Option<fn(Type) -> bool> {
    fn text(t: Type) -> bool {
        t == Type::Text
    }
    fn text_or_blob(t: Type) -> bool {
        matches!(t, Type::Text | Type::Blob)
    }
    fn integer(t: Type) -> bool {
        t == Type::Integer
    }
    fn real(t: Type) -> bool {
        t == Type::Real
    }
    fn number(t: Type) -> bool {
        matches!(t, Type::Integer | Type::Real)
    }
    Some(match (name, i) {
        ("length", _) | ("substr", 0) => text_or_blob,
        ("substr", _) | ("mod", _) => integer,
        ("abs", _) => number,
        ("round" | "floor" | "ceil", _) => real,
        ("coalesce" | "nullif", _) => return None,
        _ => text,
    })
}

/// The refusal of an argument's type, by the plan's section 3.
fn function_what(name: &str) -> &'static str {
    match name {
        "length" => "`length` takes TEXT or a BLOB",
        "lower" => "`lower` takes TEXT",
        "upper" => "`upper` takes TEXT",
        "substr" => "`substr` takes TEXT or a BLOB, then INTEGERs",
        "trim" => "`trim` takes TEXT",
        "ltrim" => "`ltrim` takes TEXT",
        "rtrim" => "`rtrim` takes TEXT",
        "replace" => "`replace` takes TEXT",
        "instr" => "`instr` takes TEXT",
        "concat" => "`concat` takes TEXT",
        "abs" => "`abs` takes a number",
        "round" => "`round` takes a REAL",
        "floor" => "`floor` takes a REAL",
        "ceil" => "`ceil` takes a REAL",
        "mod" => "`mod` takes INTEGERs",
        "coalesce" => "`coalesce` takes values of one type",
        _ => "`nullif` takes two values of one type",
    }
}

/// The type of a call's result, by the plan's sections 4 and 5.
fn function_result(name: &str, args: &[Option<Type>]) -> Option<Type> {
    match name {
        "length" | "instr" | "mod" => Some(Type::Integer),
        "round" | "floor" | "ceil" => Some(Type::Real),
        "substr" | "abs" | "nullif" => args[0],
        "coalesce" => args.iter().find_map(|t| *t),
        _ => Some(Type::Text),
    }
}

/// Every function of the plan's section 4, at each number of arguments it takes (and
/// three for those that take more), for every type of each argument: accepted with its
/// result type, or the first argument refused from left to right, or two that disagree
/// at the call.
#[test]
fn every_function_for_every_type() {
    let (_c, _magoi, db) = setup_tables("sql_types_functions");
    let mut tx = db.begin().unwrap();
    let create = "CREATE TABLE t (i INTEGER, r REAL, t TEXT, b BLOB, o BOOLEAN)";
    sql::execute(&mut tx, &sql::prepare(create).unwrap(), &Params::new()).unwrap();
    let calls: [(&str, &[usize]); 17] = [
        ("length", &[1]),
        ("lower", &[1]),
        ("upper", &[1]),
        ("substr", &[2, 3]),
        ("trim", &[1, 2]),
        ("ltrim", &[1, 2]),
        ("rtrim", &[1, 2]),
        ("replace", &[3]),
        ("instr", &[2]),
        ("concat", &[2, 3]),
        ("abs", &[1]),
        ("round", &[1]),
        ("floor", &[1]),
        ("ceil", &[1]),
        ("mod", &[2]),
        ("coalesce", &[2, 3]),
        ("nullif", &[2]),
    ];
    let mut checked = 0;
    for (name, counts) in calls {
        for &n in counts {
            let combinations = OPERANDS.len().pow(n as u32);
            for c in 0..combinations {
                let args: Vec<(&str, Option<Type>)> = (0..n)
                    .map(|k| OPERANDS[c / OPERANDS.len().pow(k as u32) % OPERANDS.len()])
                    .collect();
                let written: Vec<&str> = args.iter().map(|(x, _)| *x).collect();
                let types: Vec<Option<Type>> = args.iter().map(|(_, t)| *t).collect();
                let expr = format!("{name}({})", written.join(", "));
                let what = function_what(name);
                let mut want = None;
                for (k, (x, ty)) in args.iter().enumerate() {
                    let Some(ty) = ty else { continue };
                    match function_takes(name, k) {
                        Some(ok) if !ok(*ty) => {
                            want = Some(Want::Type(what, vec![Some(*ty)], x.to_string()));
                        }
                        Some(_) => {}
                        None if name == "coalesce" => {
                            let agreed = types[..k].iter().find_map(|t| *t);
                            if agreed.is_some_and(|a| a != *ty) {
                                want =
                                    Some(Want::Type(what, vec![agreed, Some(*ty)], expr.clone()));
                            }
                        }
                        None => {
                            if k == 1 && !comparable(types[0], types[1]) {
                                want = Some(Want::Type(what, types.clone(), expr.clone()));
                            }
                        }
                    }
                    if want.is_some() {
                        break;
                    }
                }
                let want = want.unwrap_or_else(|| Want::Ok(function_result(name, &types)));
                let text = format!("SELECT {expr} FROM t");
                assert_eq!(got(&mut tx, &text, &expr), want, "{text}");
                checked += 1;
            }
        }
    }
    // 6, 36 and 216 combinations at one, two and three arguments: seven functions of
    // one, the three `trim`s at one and two, `instr`, `mod` and `nullif` at two,
    // `substr`, `concat` and `coalesce` at two and three, and `replace` at three.
    let ones = 7 + 3;
    let twos = 3 + 3 + 3;
    let threes = 3 + 1;
    assert_eq!(checked, ones * 6 + twos * 36 + threes * 216);
}

/// `LIKE`, `NOT LIKE` and `LIKE ... ESCAPE` for every type of each operand: each TEXT
/// or an untyped NULL, the first refused from left to right at its own span; the result
/// a BOOLEAN.
#[test]
fn like_for_every_type() {
    let (_c, _magoi, db) = setup_tables("sql_types_like");
    let mut tx = db.begin().unwrap();
    let create = "CREATE TABLE t (i INTEGER, r REAL, t TEXT, b BLOB, o BOOLEAN)";
    sql::execute(&mut tx, &sql::prepare(create).unwrap(), &Params::new()).unwrap();
    let text_or_null = |t: Option<Type>| matches!(t, None | Some(Type::Text));
    let what = "`LIKE` takes TEXT";
    let mut checked = 0;
    for (x, tx_) in OPERANDS {
        for (y, ty) in OPERANDS {
            let first_wrong = |operands: &[(&str, Option<Type>)]| {
                operands
                    .iter()
                    .find(|(_, t)| !text_or_null(*t))
                    .map(|(name, t)| Want::Type(what, vec![*t], name.to_string()))
            };
            for form in ["LIKE", "NOT LIKE"] {
                let expr = format!("{x} {form} {y}");
                let want =
                    first_wrong(&[(x, tx_), (y, ty)]).unwrap_or(Want::Ok(Some(Type::Boolean)));
                let text = format!("SELECT {expr} FROM t");
                assert_eq!(got(&mut tx, &text, &expr), want, "{text}");
                checked += 1;
            }
            for (z, tz) in OPERANDS {
                let expr = format!("{x} LIKE {y} ESCAPE {z}");
                let want = first_wrong(&[(x, tx_), (y, ty), (z, tz)])
                    .unwrap_or(Want::Ok(Some(Type::Boolean)));
                let text = format!("SELECT {expr} FROM t");
                assert_eq!(got(&mut tx, &text, &expr), want, "{text}");
                checked += 1;
            }
        }
    }
    assert_eq!(checked, 36 * 2 + 216);
}

/// Each aggregate (`docs/sql-aggregates-plan.md`, section 4) for every type of its
/// argument, and `HAVING` for every type, against a rule written here: `count`, `min`
/// and `max` take any type, `sum` and `avg` a number; `count` gives an INTEGER, `avg`
/// a REAL, the others the argument's type; a `HAVING` takes a BOOLEAN.
#[test]
fn every_aggregate_for_every_type() {
    let (_c, _magoi, db) = setup_tables("sql_types_aggregates");
    let mut tx = db.begin().unwrap();
    let create = "CREATE TABLE t (i INTEGER, r REAL, t TEXT, b BLOB, o BOOLEAN)";
    sql::execute(&mut tx, &sql::prepare(create).unwrap(), &Params::new()).unwrap();
    let mut checked = 0;
    for (x, ty) in OPERANDS {
        for name in ["count", "sum", "avg", "min", "max"] {
            for distinct in ["", "DISTINCT "] {
                let expr = format!("{name}({distinct}{x})");
                let want = match name {
                    "count" => Want::Ok(Some(Type::Integer)),
                    "sum" | "avg" if !number_or_null(ty) => {
                        let what = if name == "sum" {
                            "`sum` takes a number"
                        } else {
                            "`avg` takes a number"
                        };
                        Want::Type(what, vec![ty], x.to_string())
                    }
                    "avg" => Want::Ok(Some(Type::Real)),
                    _ => Want::Ok(ty),
                };
                let text = format!("SELECT {expr} FROM t");
                assert_eq!(got(&mut tx, &text, &expr), want, "{text}");
                checked += 1;
            }
        }
        let text = format!("SELECT count(*) FROM t HAVING {x}");
        let want = if boolean_or_null(ty) {
            Want::Ok(Some(Type::Integer))
        } else {
            Want::Type("`HAVING` takes a BOOLEAN", vec![ty], x.to_string())
        };
        assert_eq!(got(&mut tx, &text, x), want, "{text}");
        checked += 1;
    }
    assert_eq!(checked, 6 * 11);
}

/// An `ON` (`docs/sql-joins-plan.md`, section 5) of each operand, and of each type of
/// a column of the joined table: BOOLEAN or an untyped NULL, else `Type` at the `ON`.
#[test]
fn an_on_for_every_type() {
    let (_c, _magoi, db) = setup_tables("sql_types_on");
    let mut tx = db.begin().unwrap();
    for create in [
        "CREATE TABLE t (i INTEGER, r REAL, t TEXT, b BLOB, o BOOLEAN)",
        "CREATE TABLE u (i INTEGER, r REAL, t TEXT, b BLOB, o BOOLEAN)",
    ] {
        sql::execute(&mut tx, &sql::prepare(create).unwrap(), &Params::new()).unwrap();
    }
    for (operand, ty) in OPERANDS {
        for column in [operand.to_string(), format!("u.{operand}")] {
            if column == "u.NULL" {
                continue;
            }
            // A bare name two tables have is ambiguous: the ON names `u`'s or `t`'s.
            let on = if column.starts_with("u.") || operand == "NULL" {
                column.clone()
            } else {
                format!("t.{operand}")
            };
            let text = format!("SELECT t.i FROM t JOIN u ON {on}");
            let prepared = sql::prepare(&text).unwrap();
            let got = match sql::execute(&mut tx, &prepared, &Params::new()) {
                Ok(result) => {
                    assert!(result.is_empty());
                    Want::Ok(Some(Type::Boolean))
                }
                Err(Error::Type { what, found, span }) => {
                    Want::Type(what, found, text[span.start..span.end].to_string())
                }
                Err(err) => panic!("{text}: {err:?}"),
            };
            let want = if boolean_or_null(ty) {
                Want::Ok(Some(Type::Boolean))
            } else {
                Want::Type("`ON` takes a BOOLEAN", vec![ty], on.clone())
            };
            assert_eq!(got, want, "{text}");
        }
    }
}

/// The three forms of a subquery (`docs/sql-subqueries-plan.md`, section 4) for every
/// type of the operand and of the subquery's column: a scalar of its column's type, and
/// compared as `=` compares; `EXISTS` a BOOLEAN; `IN` a BOOLEAN where `=` takes the two,
/// else `Type` at the whole form.
#[test]
fn every_subquery_form_for_every_type() {
    let (_c, _magoi, db) = setup_tables("sql_types_subqueries");
    let mut tx = db.begin().unwrap();
    for create in [
        "CREATE TABLE t (i INTEGER, r REAL, t TEXT, b BLOB, o BOOLEAN)",
        "CREATE TABLE u (i INTEGER, r REAL, t TEXT, b BLOB, o BOOLEAN)",
    ] {
        sql::execute(&mut tx, &sql::prepare(create).unwrap(), &Params::new()).unwrap();
    }
    for (c, cty) in OPERANDS {
        let sub = format!("(SELECT {c} FROM u)");
        let text = format!("SELECT {sub} FROM t");
        assert_eq!(got(&mut tx, &text, &sub), Want::Ok(cty), "{text}");
        let exists = format!("EXISTS {sub}");
        let text = format!("SELECT {exists} FROM t");
        assert_eq!(
            got(&mut tx, &text, &exists),
            Want::Ok(Some(Type::Boolean)),
            "{text}"
        );
        for (x, xty) in OPERANDS {
            let form = format!("{x} IN {sub}");
            let text = format!("SELECT {form} FROM t");
            let want = if comparable(xty, cty) {
                Want::Ok(Some(Type::Boolean))
            } else {
                Want::Type(
                    "`IN` takes values of one type",
                    vec![xty, cty],
                    form.clone(),
                )
            };
            assert_eq!(got(&mut tx, &text, &form), want, "{text}");
            let form = format!("{x} = {sub}");
            let text = format!("SELECT {form} FROM t");
            let want = if comparable(xty, cty) {
                Want::Ok(Some(Type::Boolean))
            } else {
                Want::Type(
                    "`=` takes two values of one type",
                    vec![xty, cty],
                    form.clone(),
                )
            };
            assert_eq!(got(&mut tx, &text, &form), want, "{text}");
        }
    }
}

/// A quantified comparison (`docs/sql-quantified-plan.md`, section 5) for every type of
/// the operand and of the subquery's column, each of the twelve: a BOOLEAN where its
/// operator takes the two, else `Type` with the operator's own text at the whole form,
/// for `= ANY` and `<> ALL` too.
#[test]
fn every_quantified_comparison_for_every_type() {
    let (_c, _magoi, db) = setup_tables("sql_types_quantified");
    let mut tx = db.begin().unwrap();
    for create in [
        "CREATE TABLE t (i INTEGER, r REAL, t TEXT, b BLOB, o BOOLEAN)",
        "CREATE TABLE u (i INTEGER, r REAL, t TEXT, b BLOB, o BOOLEAN)",
    ] {
        sql::execute(&mut tx, &sql::prepare(create).unwrap(), &Params::new()).unwrap();
    }
    for (c, cty) in OPERANDS {
        for (x, xty) in OPERANDS {
            for op in ["=", "<>", "<", "<=", ">", ">="] {
                for quantifier in ["ANY", "SOME", "ALL"] {
                    let form = format!("{x} {op} {quantifier} (SELECT {c} FROM u)");
                    let want = if comparable(xty, cty) {
                        Want::Ok(Some(Type::Boolean))
                    } else {
                        Want::Type(compare_what(op), vec![xty, cty], form.clone())
                    };
                    for text in [
                        format!("SELECT {form} FROM t"),
                        format!("SELECT i FROM t WHERE {form}"),
                    ] {
                        assert_eq!(got(&mut tx, &text, &form), want, "{text}");
                    }
                }
            }
        }
    }
}

/// The forms over rows (`docs/sql-row-values-plan.md`, section 5) for every type of a
/// pair's two elements, the pair first and second in its row: a BOOLEAN where the
/// pair's operator takes the two, else `Type` with the operator's own text, the pair's
/// two types, at the whole form. The other pair is of one type, so that it passes.
#[test]
fn every_form_over_rows_for_every_type() {
    let (_c, _magoi, db) = setup_tables("sql_types_rows");
    let mut tx = db.begin().unwrap();
    let create = "CREATE TABLE t (i INTEGER, r REAL, t TEXT, b BLOB, o BOOLEAN)";
    sql::execute(&mut tx, &sql::prepare(create).unwrap(), &Params::new()).unwrap();
    let mut checked = 0;
    for (x, xty) in OPERANDS {
        for (y, yty) in OPERANDS {
            let ok = comparable(xty, yty);
            let mut forms: Vec<(String, &'static str)> = Vec::new();
            for op in ["=", "<>", "<", "<=", ">", ">="] {
                forms.push((format!("({x}, i) {op} ({y}, 1)"), compare_what(op)));
                forms.push((format!("(i, {x}) {op} (1, {y})"), compare_what(op)));
            }
            let between = "`BETWEEN` takes values of one type";
            forms.push((format!("({x}, i) BETWEEN ({y}, 1) AND ({x}, 2)"), between));
            forms.push((
                format!("(i, {x}) NOT BETWEEN (1, {x}) AND (2, {y})"),
                between,
            ));
            let within = "`IN` takes values of one type";
            forms.push((format!("({x}, i) IN (({x}, 1), ({y}, 2))"), within));
            forms.push((format!("(i, {x}) NOT IN ((1, {y}))"), within));
            for (form, what) in forms {
                let want = if ok {
                    Want::Ok(Some(Type::Boolean))
                } else {
                    Want::Type(what, vec![xty, yty], form.clone())
                };
                for text in [
                    format!("SELECT {form} FROM t"),
                    format!("SELECT i FROM t WHERE {form}"),
                ] {
                    assert_eq!(got(&mut tx, &text, &form), want, "{text}");
                    checked += 1;
                }
            }
        }
    }
    assert_eq!(checked, 6 * 6 * 16 * 2);
}

/// The result columns of a compound (`docs/sql-union-plan.md`, section 4) for every pair
/// of types, the untyped NULL among them, under `UNION` and `UNION ALL`, as the first arm
/// and as the second: one type, the first arm's that has one, an untyped NULL fitting any;
/// two that differ `Type` at the later arm's item, nothing converted. Then a compound as
/// each form of subquery for every type of its column, as one `SELECT` is.
#[test]
fn a_compounds_columns_for_every_type() {
    let (_c, _magoi, db) = setup_tables("sql_types_union");
    let mut tx = db.begin().unwrap();
    for create in [
        "CREATE TABLE t (i INTEGER, r REAL, t TEXT, b BLOB, o BOOLEAN)",
        "CREATE TABLE u (i INTEGER, r REAL, t TEXT, b BLOB, o BOOLEAN)",
    ] {
        sql::execute(&mut tx, &sql::prepare(create).unwrap(), &Params::new()).unwrap();
    }
    const WHAT: &str = "the SELECTs of a UNION give a column values of one type";
    for (a, aty) in OPERANDS {
        for (b, bty) in OPERANDS {
            for op in ["UNION", "UNION ALL"] {
                let text = format!("SELECT {a} FROM t {op} SELECT {b} FROM u");
                let want = match (aty, bty) {
                    (Some(x), Some(y)) if x != y => Want::Type(WHAT, vec![aty, bty], b.into()),
                    _ => Want::Ok(aty.or(bty)),
                };
                assert_eq!(got(&mut tx, &text, b), want, "{text}");
            }
        }
    }
    for (c, cty) in OPERANDS {
        let sub = format!("(SELECT NULL FROM u UNION SELECT {c} FROM u)");
        let text = format!("SELECT {sub} FROM t");
        assert_eq!(got(&mut tx, &text, &sub), Want::Ok(cty), "{text}");
        for (x, xty) in OPERANDS {
            let form = format!("{x} IN {sub}");
            let text = format!("SELECT {form} FROM t");
            let want = if comparable(xty, cty) {
                Want::Ok(Some(Type::Boolean))
            } else {
                Want::Type(
                    "`IN` takes values of one type",
                    vec![xty, cty],
                    form.clone(),
                )
            };
            assert_eq!(got(&mut tx, &text, &form), want, "{text}");
        }
    }
}
