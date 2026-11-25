//! The stack (`docs/sql-expressions-plan.md`, sections 12 and 15, `depth`): the
//! tallest trees the parser gives that pass the types, each planned, run, formatted
//! with `{:?}` and `{:#?}`, cloned, compared and dropped, on a thread of 1 MiB. The
//! binder, the evaluator and the derived traits of `Bound` all recurse on the
//! expression, whose height the parser bounds at 128. The writes take the same
//! expressions, as values, assignments, `WHERE`s and source queries; and a tail
//! (`docs/sql-order-limit-plan.md`, section 16) as a sort key, a `LIMIT` and an
//! `OFFSET`, of a query, a write and a source query.
//!
//! The margin, as measured (the plan's Implementation notes, step 7), is in
//! `.claude/rules/sql.md`.

use super::support::{Sim, setup_tables};
use crate::model::tables::{Tx, Value};
use crate::sql::{self, Params};

/// The stack the test runs on, in KiB: 1,024, or `SQL_DEPTH_STACK_KIB` to measure
/// the margin (`SQL_DEPTH_STACK_KIB=448 cargo test -p db the_tallest_trees`).
fn stack() -> usize {
    let kib = std::env::var("SQL_DEPTH_STACK_KIB")
        .ok()
        .and_then(|k| k.parse().ok())
        .unwrap_or(1024);
    kib * 1024
}

/// The largest `n` up to `max` for which `make(n)` parses, and its text.
fn tallest(max: usize, make: impl Fn(usize) -> String) -> (usize, String) {
    (1..=max)
        .rev()
        .map(|n| (n, make(n)))
        .find(|(_, text)| sqlparse::parse(text).is_ok())
        .expect("one parses")
}

/// The statements: each shape at the tallest the parser takes.
fn statements() -> Vec<(&'static str, usize, String)> {
    let mut out = Vec::new();
    let (n, text) = tallest(200, |n| format!("SELECT i{} FROM t", " + i".repeat(n)));
    out.push(("a chain of `+`", n, text));
    let (n, text) = tallest(200, |n| {
        format!("SELECT o FROM t WHERE o{}", " BETWEEN o AND o".repeat(n))
    });
    out.push(("a chain of BETWEEN", n, text));
    let (n, text) = tallest(200, |n| {
        format!("SELECT o FROM t WHERE {}o", "NOT ".repeat(n))
    });
    out.push(("NOT nested", n, text));
    let (n, text) = tallest(200, |n| format!("SELECT {}i FROM t", "- ".repeat(n)));
    out.push(("unary `-` nested", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT {}i{} FROM t",
            "CAST(".repeat(n),
            " AS INTEGER)".repeat(n)
        )
    });
    out.push(("CAST nested", n, text));
    let (n, text) = tallest(200, |n| {
        format!("SELECT o FROM t WHERE o{}", " = o".repeat(n))
    });
    out.push(("a chain of `=`", n, text));
    let (n, text) = tallest(200, |n| {
        format!("SELECT o FROM t WHERE o{}", " IN (o)".repeat(n))
    });
    out.push(("a chain of IN", n, text));
    let (n, text) = tallest(200, |n| format!("SELECT o{} FROM t", " IS NULL".repeat(n)));
    out.push(("a chain of IS NULL", n, text));
    let (n, text) = tallest(200, |n| format!("SELECT o{} FROM t", " IS TRUE".repeat(n)));
    out.push(("a chain of IS TRUE", n, text));
    let (n, text) = tallest(200, |n| {
        format!("SELECT s{} FROM t", " COLLATE nocase".repeat(n))
    });
    out.push(("a chain of COLLATE", n, text));
    let (n, text) = tallest(200, |n| {
        format!("SELECT i FROM t WHERE o{}", " AND o".repeat(n))
    });
    // A flat list: as long as asked for, one level tall.
    out.push(("a chain of AND", n, text));
    out.extend(tails());
    out.extend(writes());
    out
}

/// The tallest expressions in a query's tail: a sort key, a `LIMIT` and an `OFFSET`,
/// which fold to one value.
fn tails() -> Vec<(&'static str, usize, String)> {
    let mut out = Vec::new();
    let (n, text) = tallest(200, |n| {
        format!("SELECT i FROM t ORDER BY o{}", " BETWEEN o AND o".repeat(n))
    });
    out.push(("a sort key: a chain of BETWEEN", n, text));
    let (n, text) = tallest(200, |n| {
        format!("SELECT i FROM t ORDER BY {}i DESC", "- ".repeat(n))
    });
    out.push(("a sort key: unary `-` nested", n, text));
    let (n, text) = tallest(200, |n| {
        format!("SELECT i FROM t LIMIT 1{}", " + 0".repeat(n))
    });
    out.push(("a LIMIT: a chain of `+`", n, text));
    let (n, text) = tallest(200, |n| {
        format!("SELECT i FROM t LIMIT 1 OFFSET {}0", "- ".repeat(n))
    });
    out.push(("an OFFSET: unary `-` nested", n, text));
    out
}

/// The writes (`docs/sql-writes-plan.md`, section 15): the tallest expressions as a
/// value of `VALUES`, as an assignment, as a write's `WHERE`, and in the source query of
/// an `INSERT`, which the parser reaches below the statement. Run after the queries,
/// since they add rows, and the `DELETE` last.
fn writes() -> Vec<(&'static str, usize, String)> {
    let mut out = Vec::new();
    let (n, text) = tallest(200, |n| {
        format!("INSERT INTO t (i) VALUES (0{})", " + 0".repeat(n))
    });
    out.push(("VALUES: a chain of `+`", n, text));
    let (n, text) = tallest(200, |n| {
        format!("INSERT INTO t (i) VALUES ({}0)", "- ".repeat(n))
    });
    out.push(("VALUES: unary `-` nested", n, text));
    let (n, text) = tallest(200, |n| format!("UPDATE t SET i = i{}", " + i".repeat(n)));
    out.push(("an assignment: a chain of `+`", n, text));
    let (n, text) = tallest(200, |n| {
        format!("UPDATE t SET o = o{}", " BETWEEN o AND o".repeat(n))
    });
    out.push(("an assignment: a chain of BETWEEN", n, text));
    let (n, text) = tallest(200, |n| {
        format!("UPDATE t SET i = 0 WHERE {}o", "NOT ".repeat(n))
    });
    out.push(("a write's WHERE: NOT nested", n, text));
    let (n, text) = tallest(200, |n| {
        format!("INSERT INTO t (i) SELECT i{} FROM t", " + i".repeat(n))
    });
    out.push(("a source query: a chain of `+`", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "INSERT INTO t (i) SELECT i FROM t WHERE o{}",
            " BETWEEN o AND o".repeat(n)
        )
    });
    out.push(("a source query's WHERE: a chain of BETWEEN", n, text));
    let (n, text) = tallest(200, |n| {
        format!("UPDATE t SET i = 0 ORDER BY i{} LIMIT 1", " + i".repeat(n))
    });
    out.push(("an UPDATE's sort key: a chain of `+`", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "UPDATE t SET i = 0 ORDER BY i LIMIT 1 OFFSET 0{}",
            " * 0".repeat(n)
        )
    });
    out.push(("an UPDATE's OFFSET: a chain of `*`", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "INSERT INTO t (i) SELECT i FROM t ORDER BY o{} LIMIT 1",
            " BETWEEN o AND o".repeat(n)
        )
    });
    out.push(("a source query's sort key: a chain of BETWEEN", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "INSERT INTO t (i) SELECT i FROM t LIMIT {}1",
            "- - ".repeat(n)
        )
    });
    out.push(("a source query's LIMIT: unary `-` nested", n, text));
    let (n, text) = tallest(200, |n| {
        format!("DELETE FROM t WHERE o{}", " BETWEEN o AND o".repeat(n))
    });
    out.push(("a DELETE's WHERE: a chain of BETWEEN", n, text));
    let (n, text) = tallest(200, |n| {
        format!("DELETE FROM t ORDER BY {}i LIMIT 1", "- ".repeat(n))
    });
    out.push(("a DELETE's sort key: unary `-` nested", n, text));
    out
}

/// Plans, formats, clones, compares, drops and runs each statement in `tx`.
fn run_all(tx: &mut Tx<Sim>, statements: &[(&str, usize, String)]) {
    for (what, n, text) in statements {
        let (what, n) = (*what, *n);
        let prepared = sql::prepare(text).unwrap();
        let plan = sql::create_plan(tx, &prepared, &Params::new())
            .unwrap_or_else(|err| panic!("{what} ({n}): {err:?}"));
        let short = format!("{plan:?}");
        let pretty = format!("{plan:#?}");
        // `VALUES` folds its constants whole, to one value, and so do a `LIMIT` and
        // an `OFFSET`.
        let folded =
            what.starts_with("VALUES") || what.contains("LIMIT") || what.contains("OFFSET");
        assert!(
            (folded || short.len() > n) && pretty.len() > short.len(),
            "{what}"
        );
        let copy = plan.0.clone();
        assert!(copy == plan.0, "{what}");
        drop(copy);
        drop(plan);
        let result = sql::execute(tx, &prepared, &Params::new())
            .unwrap_or_else(|err| panic!("{what} ({n}): {err:?}"));
        // NOT nested an odd number of times keeps no row.
        assert!(result.len() <= 1, "{what}");
    }
}

#[test]
fn the_tallest_trees_fit_on_a_1_mib_stack() {
    let statements = statements();
    let shapes: Vec<(&str, usize)> = statements.iter().map(|(w, n, _)| (*w, *n)).collect();
    // The parser's limits, as `.claude/rules/sqlparse.md` gives them: a chain of 127
    // binary or keyword operators, and 63 nested prefixes. Each chain goes through
    // another function of the binder and the evaluator; `COLLATE` through the binder
    // alone.
    assert_eq!(
        shapes,
        [
            ("a chain of `+`", 127),
            ("a chain of BETWEEN", 127),
            ("NOT nested", 63),
            ("unary `-` nested", 63),
            ("CAST nested", 63),
            ("a chain of `=`", 127),
            ("a chain of IN", 127),
            ("a chain of IS NULL", 127),
            ("a chain of IS TRUE", 127),
            ("a chain of COLLATE", 127),
            ("a chain of AND", 200),
            ("a sort key: a chain of BETWEEN", 127),
            ("a sort key: unary `-` nested", 63),
            ("a LIMIT: a chain of `+`", 127),
            ("an OFFSET: unary `-` nested", 63),
            ("VALUES: a chain of `+`", 127),
            ("VALUES: unary `-` nested", 63),
            ("an assignment: a chain of `+`", 127),
            ("an assignment: a chain of BETWEEN", 127),
            ("a write's WHERE: NOT nested", 63),
            ("a source query: a chain of `+`", 127),
            ("a source query's WHERE: a chain of BETWEEN", 127),
            ("an UPDATE's sort key: a chain of `+`", 127),
            ("an UPDATE's OFFSET: a chain of `*`", 127),
            ("a source query's sort key: a chain of BETWEEN", 127),
            ("a source query's LIMIT: unary `-` nested", 31),
            ("a DELETE's WHERE: a chain of BETWEEN", 127),
            ("a DELETE's sort key: unary `-` nested", 63),
        ]
    );
    // The table, on the test's own thread: only the statements run on the small one.
    let (_c, _magoi, db) = setup_tables("sql_depth");
    let mut tx = db.begin().unwrap();
    let create = sql::prepare("CREATE TABLE t (i INTEGER, o BOOLEAN, s TEXT)").unwrap();
    sql::execute(&mut tx, &create, &Params::new()).unwrap();
    let table = tx.table("t").unwrap().unwrap();
    tx.insert(
        &table,
        &[Value::Integer(0), Value::Boolean(true), Value::text("a")],
    )
    .unwrap();
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(stack())
            .spawn_scoped(scope, || run_all(&mut tx, &statements))
            .unwrap()
            .join()
            .unwrap();
    });
}
