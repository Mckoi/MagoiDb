//! `UNION` and `UNION ALL` (`docs/sql-union-plan.md`, sections 3 to 6 and 11, `union`):
//! the chains, their rows and the order they come in; the row kept of equal ones, by an
//! index and by a scan; the result's columns (their number, names, types and
//! collations, and each refusal's text and span); the tail over the result row; what is
//! read; arms of every kind; and the plan. What a script file can hold of them is in
//! `sqltests/select/union.sqltest` and the files beside it.

use super::support::{
    Sim, assert_invalid, assert_name, assert_unsupported, at, first, query, query_with, run,
    setup_tables,
};
use crate::model::tables::{Collations, Db, Tx, Type, Value};
use crate::sql::exec::{self, note};
use crate::sql::plan::{Access, Ids, Node, Union, union};
use crate::sql::{self, Error, NameError, Params};

/// `t` (`s` in `nocase`) and `u` (`x` in `binary`), section 17's tables, and `ti`, `t`
/// again with an index on `a` and one on `s`.
fn setup(
    name: &str,
) -> (
    crate::test_support::SimCluster,
    crate::engine::Engine<Sim>,
    Db<Sim>,
) {
    let (c, engine, db) = setup_tables(name);
    let mut tx = db.begin().unwrap();
    let t_rows = "(1, 3, 'B', 1.0), (2, 1, 'a', 2.5), (3, 3, 'b', NULL), \
        (4, NULL, NULL, NULL), (5, NULL, 'A', 3.0)";
    for text in [
        "CREATE TABLE t (id INTEGER, a INTEGER, s TEXT COLLATE nocase, r REAL)".to_string(),
        format!("INSERT INTO t VALUES {t_rows}"),
        "CREATE TABLE u (id INTEGER, b INTEGER, x TEXT, q REAL)".to_string(),
        "INSERT INTO u VALUES (1, 1, 'A', 1.0), (2, 2, 'b', 2.0), (3, NULL, 'c', NULL), \
         (4, 3, 'B', 3.0)"
            .to_string(),
        "CREATE TABLE ti (id INTEGER, a INTEGER, s TEXT COLLATE nocase, r REAL)".to_string(),
        format!("INSERT INTO ti VALUES {t_rows}"),
        "CREATE INDEX ti_a ON ti (a)".to_string(),
        "CREATE INDEX ti_s ON ti (s)".to_string(),
    ] {
        run(&mut tx, &text).unwrap_or_else(|err| panic!("{text}: {err:?}"));
    }
    tx.commit().unwrap();
    (c, engine, db)
}

fn int(i: i64) -> Value {
    Value::Integer(i)
}

fn txt(s: &str) -> Value {
    Value::text(s)
}

const N: Value = Value::Null;

/// Rows of one column each.
fn col(values: &[Value]) -> Vec<Vec<Value>> {
    values.iter().map(|v| vec![v.clone()]).collect()
}

/// The rows of `text` in `tx`, run with `factor`.
#[track_caller]
fn rows_at(tx: &mut Tx<Sim>, text: &str, factor: u64) -> Vec<Vec<Value>> {
    let prepared = sql::prepare(text).unwrap();
    let plan = sql::create_plan(tx, &prepared, &Params::new()).unwrap();
    match exec::run_with(tx, plan, factor) {
        Ok(result) => result.rows().to_vec(),
        Err(err) => panic!("{text}: {err:?}"),
    }
}

/// The compound `text` plans to.
#[track_caller]
fn compound(tx: &Tx<Sim>, text: &str) -> Union {
    let prepared = sql::prepare(text).unwrap();
    match sql::create_plan(tx, &prepared, &Params::new()).unwrap().0 {
        Node::Union(compound) => *compound,
        other => panic!("not a compound: {other:?}"),
    }
}

#[test]
fn the_chains_apply_from_left_to_right() {
    let (_c, _magoi, db) = setup("sql_union_chains");
    let mut tx = db.begin().unwrap();
    // t's `a`: 3, 1, 3, NULL, NULL; u's `b`: 1, 2, NULL, 3. A plain `UNION` gives each
    // row once, at its first appearance, two NULLs equal.
    assert_eq!(
        query(&mut tx, "SELECT a FROM t UNION SELECT b FROM u"),
        col(&[int(3), int(1), N, int(2)])
    );
    assert_eq!(
        query(&mut tx, "SELECT a FROM t UNION ALL SELECT b FROM u"),
        col(&[int(3), int(1), int(3), N, N, int(1), int(2), N, int(3)])
    );
    // The last `UNION` drops the duplicates the `UNION ALL` before it kept.
    assert_eq!(
        query(
            &mut tx,
            "SELECT a FROM t UNION ALL SELECT b FROM u UNION SELECT 9 FROM u"
        ),
        col(&[int(3), int(1), N, int(2), int(9)])
    );
    // A `UNION ALL` after the last `UNION` appends every row, those equal to one before.
    assert_eq!(
        query(
            &mut tx,
            "SELECT a FROM t UNION SELECT b FROM u UNION ALL SELECT 3 FROM u"
        ),
        col(&[int(3), int(1), N, int(2), int(3), int(3), int(3), int(3)])
    );
    // A plain `UNION` drops the equal rows of one arm too: `SELECT DISTINCT`'s rows.
    let mut once = query(&mut tx, "SELECT a FROM t UNION SELECT a FROM t WHERE FALSE");
    let mut distinct = query(&mut tx, "SELECT DISTINCT a FROM t");
    assert_eq!(once, col(&[int(3), int(1), N]));
    once.sort_by(|x, y| format!("{x:?}").cmp(&format!("{y:?}")));
    distinct.sort_by(|x, y| format!("{x:?}").cmp(&format!("{y:?}")));
    assert_eq!(once, distinct);
    // A chain of `UNION ALL` alone keeps every row, of three arms too.
    assert_eq!(
        query(
            &mut tx,
            "SELECT b FROM u UNION ALL SELECT a FROM t WHERE id < 3 \
             UNION ALL SELECT b FROM u WHERE b > 1"
        )
        .len(),
        8
    );
    // Rows of two columns are equal when both are: under `nocase` here, the written
    // `COLLATE` settling the column's collation (section 4).
    assert_eq!(
        query(
            &mut tx,
            "SELECT a, s FROM t UNION SELECT b, x COLLATE nocase FROM u"
        ),
        vec![
            vec![int(3), txt("B")],
            vec![int(1), txt("a")],
            vec![N, N],
            vec![N, txt("A")],
            vec![int(2), txt("b")],
            vec![N, txt("c")],
        ]
    );
    // Twelve arms, each of one row `i % 4`, the eighth operator the last `UNION`: the
    // first nine arms give 0 to 3 once, and the last three 1, 2 and 3 again.
    let mut text_of = String::from("SELECT 0 FROM u WHERE b = 1");
    for i in 1..12 {
        let op = if i == 8 { "UNION" } else { "UNION ALL" };
        text_of.push_str(&format!(" {op} SELECT {} FROM u WHERE b = 1", i % 4));
    }
    assert_eq!(compound(&tx, &text_of).once, 9);
    assert_eq!(
        query(&mut tx, &text_of),
        col(&[int(0), int(1), int(2), int(3), int(1), int(2), int(3)])
    );
}

#[test]
fn the_row_kept_and_the_order_by_an_index_and_by_a_scan() {
    let (_c, _magoi, db) = setup("sql_union_kept");
    // `tk`, `ti` with `id` its key.
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE tk (id INTEGER PRIMARY KEY, a INTEGER, s TEXT COLLATE nocase, r REAL)",
        "INSERT INTO tk SELECT * FROM ti",
        "CREATE INDEX tk_s ON tk (s)",
    ] {
        run(&mut tx, text).unwrap();
    }
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    // `t`'s `s` in row id order: 'B', 'a', 'b', NULL, 'A'. Of equal rows the first met is
    // given, an arm's in row id order whatever its access: by a scan of `t`, and through
    // `ti_s` read by id always, by a walk always and by the factor between.
    for table in ["t", "ti"] {
        let text =
            format!("SELECT s FROM {table} WHERE s >= 'a' UNION SELECT x COLLATE nocase FROM u");
        for factor in [0, exec::WALK_FACTOR, u64::MAX] {
            assert_eq!(
                rows_at(&mut tx, &text, factor),
                col(&[txt("B"), txt("a"), txt("c")]),
                "{text} at {factor}"
            );
        }
        // A `LIMIT` with no `ORDER BY` takes the first rows given.
        let text = format!(
            "SELECT s FROM {table} WHERE s >= 'a' UNION ALL SELECT x COLLATE nocase FROM u \
             LIMIT 3"
        );
        assert_eq!(
            rows_at(&mut tx, &text, 0),
            col(&[txt("B"), txt("a"), txt("b")]),
            "{text}"
        );
    }
    // The arm's read through an index is in row id order (assumption 6); a statement of
    // one `SELECT` reads as before.
    let plan = compound(
        &tx,
        "SELECT a FROM ti WHERE a > 1 UNION ALL SELECT b FROM u",
    );
    assert!(
        matches!(
            &plan.arms[0],
            Node::Query {
                access: Access::Index {
                    ids: Ids::Sorted,
                    ..
                },
                ..
            }
        ),
        "{plan:?}"
    );
    let prepared = sql::prepare("SELECT a FROM ti WHERE a > 1").unwrap();
    let plan = sql::create_plan(&tx, &prepared, &Params::new()).unwrap();
    assert!(format!("{plan:?}").contains("ids: Any"), "{plan:?}");
    // The spelling kept of equal rows is the earlier arm's.
    assert_eq!(
        query(
            &mut tx,
            "SELECT x COLLATE nocase FROM u UNION SELECT s FROM t WHERE s IS NOT NULL"
        ),
        col(&[txt("A"), txt("b"), txt("c")])
    );
    // An arm whose `DISTINCT` the proofs leave out (`id` is `tk`'s key) is marked again to
    // read in row id order (`docs/sql-proofs-plan.md`, section 3): its rows come as the
    // scan's at each factor, through `tk_s`, and `u`'s `(3, 'B')` is dropped for its `(3,
    // 'b')`.
    let text =
        "SELECT DISTINCT id, s FROM tk WHERE s >= 'a' UNION SELECT b, x COLLATE nocase FROM u";
    for factor in [0, exec::WALK_FACTOR, u64::MAX] {
        assert_eq!(
            rows_at(&mut tx, text, factor),
            [
                [int(1), txt("B")],
                [int(2), txt("a")],
                [int(3), txt("b")],
                [int(5), txt("A")],
                [int(1), txt("A")],
                [int(2), txt("b")],
                [N, txt("c")],
            ],
            "{text} at {factor}"
        );
    }
}

#[test]
fn the_number_of_columns_and_their_names() {
    let (_c, _magoi, db) = setup("sql_union_columns");
    let mut tx = db.begin().unwrap();
    use union::COUNTS;
    // Refused at the first arm that differs, at its first table's name.
    let text = "SELECT a, s FROM t UNION SELECT b FROM u";
    assert_invalid(run(&mut tx, text), COUNTS, at(text, "u"));
    let text = "SELECT a FROM t UNION SELECT b FROM u UNION SELECT a, a FROM t";
    assert_invalid(run(&mut tx, text), COUNTS, at(text, "t"));
    let text = "SELECT a FROM t UNION ALL SELECT a, a FROM (SELECT a FROM t) z \
        UNION SELECT 1, 2, 3 FROM u";
    assert_invalid(run(&mut tx, text), COUNTS, at(text, "z"));
    // `*` and `t.*` count as the columns they give.
    let text = "SELECT * FROM t UNION SELECT id FROM u";
    assert_invalid(run(&mut tx, text), COUNTS, at(text, "u"));
    let text = "SELECT id FROM u UNION ALL SELECT t.* FROM t";
    assert_invalid(run(&mut tx, text), COUNTS, at(text, "t"));
    let text = "SELECT t.* FROM t UNION ALL SELECT id, b, x COLLATE nocase, q FROM u";
    assert_eq!(query(&mut tx, text).len(), 9);
    // The first arm names the columns: an alias, a column's stored name, else the text.
    for (text, names) in [
        (
            "SELECT a AS one FROM t UNION SELECT b AS two FROM u",
            vec!["one"],
        ),
        ("SELECT A FROM t UNION SELECT b FROM u", vec!["a"]),
        ("SELECT a + 1 FROM t UNION SELECT b FROM u", vec!["a + 1"]),
        ("SELECT b FROM u UNION SELECT a AS one FROM t", vec!["b"]),
        (
            "SELECT t.* FROM t UNION ALL SELECT id, b, x COLLATE nocase, q FROM u",
            vec!["id", "a", "s", "r"],
        ),
        // Two result columns of one name.
        (
            "SELECT a, a FROM t UNION ALL SELECT b, id FROM u",
            vec!["a", "a"],
        ),
    ] {
        let prepared = sql::prepare(text).unwrap();
        let result = sql::execute(&mut tx, &prepared, &Params::new()).unwrap();
        assert_eq!(result.columns(), names, "{text}");
    }
}

#[test]
fn each_column_is_of_one_type_across_the_arms() {
    let (_c, _magoi, db) = setup("sql_union_types");
    let mut tx = db.begin().unwrap();
    use union::TYPES;
    let values = [
        ("1", Some(Type::Integer)),
        ("1.5", Some(Type::Real)),
        ("'x'", Some(Type::Text)),
        ("x'01'", Some(Type::Blob)),
        ("TRUE", Some(Type::Boolean)),
        ("NULL", None),
    ];
    for (a, ta) in values {
        for (b, tb) in values {
            for op in ["UNION", "UNION ALL"] {
                let text = format!("SELECT {a} FROM t {op} SELECT {b} FROM u");
                let prepared = sql::prepare(&text).unwrap();
                let result = sql::execute(&mut tx, &prepared, &Params::new());
                match (ta, tb) {
                    (Some(x), Some(y)) if x != y => match result.unwrap_err() {
                        Error::Type { what, found, span } => {
                            assert_eq!(what, TYPES, "{text}");
                            assert_eq!(found, vec![ta, tb], "{text}");
                            assert_eq!(span, at(&text, b), "{text}");
                        }
                        err => panic!("{text}: {err:?}"),
                    },
                    // An untyped NULL fits any column; a column no arm types has none.
                    _ => {
                        let result = result.unwrap_or_else(|err| panic!("{text}: {err:?}"));
                        assert_eq!(result.types(), [ta.or(tb)], "{text}");
                    }
                }
            }
        }
    }
    // The type is the first arm's that has one; a later arm of another type is refused
    // at its item, or at its first table's name for a column of `*`.
    let text = "SELECT NULL FROM t UNION SELECT a FROM t UNION SELECT 1.5 FROM u";
    match run(&mut tx, text).unwrap_err() {
        Error::Type { what, found, span } => {
            assert_eq!(
                (what, found, span),
                (
                    TYPES,
                    vec![Some(Type::Integer), Some(Type::Real)],
                    at(text, "1.5")
                )
            );
        }
        err => panic!("{err:?}"),
    }
    let text = "SELECT id, a, s COLLATE binary, a FROM t UNION SELECT * FROM u";
    match run(&mut tx, text).unwrap_err() {
        Error::Type { what, found, span } => {
            assert_eq!(
                (what, found, span),
                (
                    TYPES,
                    vec![Some(Type::Integer), Some(Type::Real)],
                    at(text, "u")
                )
            );
        }
        err => panic!("{err:?}"),
    }
    // Nothing converts: a `CAST` in the arm does.
    assert_eq!(
        query(
            &mut tx,
            "SELECT CAST(a AS REAL) FROM t WHERE id = 2 UNION SELECT q FROM u WHERE id = 1"
        ),
        col(&[Value::Real(1.0)])
    );
    // `-0.0` is not `0.0`, as for `DISTINCT`.
    assert_eq!(
        query(
            &mut tx,
            "SELECT 0.0 FROM u WHERE id = 1 UNION SELECT -0.0 FROM u WHERE id = 1"
        ),
        col(&[Value::Real(0.0), Value::Real(-0.0)])
    );
    // A column of no type: NULLs, and a key of NULLs.
    let text = "SELECT NULL AS n, id FROM u UNION SELECT NULL, id FROM t ORDER BY n, id DESC";
    let prepared = sql::prepare(text).unwrap();
    let result = sql::execute(&mut tx, &prepared, &Params::new()).unwrap();
    assert_eq!(result.types(), [None, Some(Type::Integer)]);
    assert_eq!(
        result.rows(),
        (1..=5).rev().map(|i| vec![N, int(i)]).collect::<Vec<_>>()
    );
}

#[test]
fn a_text_columns_collation_is_settled_over_the_arms() {
    let (_c, _magoi, db) = setup("sql_union_collations");
    let mut tx = db.begin().unwrap();
    use union::{OWN, WRITTEN};
    // `t`'s `s` (nocase): 'B', 'a', 'b', NULL, 'A'; `u`'s `x` (binary): 'A', 'b', 'c', 'B'.
    // A written `COLLATE` wins, in either arm and either order.
    let nocase = col(&[txt("B"), txt("a"), N, txt("c")]);
    let binary = col(&[txt("B"), txt("a"), txt("b"), N, txt("A"), txt("c")]);
    for (text, rows) in [
        (
            "SELECT s FROM t UNION SELECT x COLLATE nocase FROM u",
            &nocase,
        ),
        (
            "SELECT s COLLATE nocase FROM t UNION SELECT x FROM u",
            &nocase,
        ),
        (
            "SELECT s COLLATE binary FROM t UNION SELECT x FROM u",
            &binary,
        ),
        (
            "SELECT s FROM t UNION SELECT x COLLATE binary FROM u",
            &binary,
        ),
        (
            "SELECT s COLLATE nocase FROM t UNION SELECT x COLLATE nocase FROM u",
            &nocase,
        ),
        // Over three arms: a `COLLATE` in any of them settles two columns that differ in
        // the other two (assumption 11).
        (
            "SELECT s FROM t UNION SELECT x FROM u UNION SELECT x COLLATE nocase FROM u",
            &nocase,
        ),
        (
            "SELECT s FROM t UNION SELECT x COLLATE nocase FROM u UNION SELECT x FROM u",
            &nocase,
        ),
        (
            "SELECT s COLLATE binary FROM t UNION SELECT x FROM u UNION SELECT s FROM t",
            &binary,
        ),
    ] {
        assert_eq!(&query(&mut tx, text), rows, "{text}");
    }
    // Two written of different names: at the second's name.
    let text = "SELECT s COLLATE binary FROM t UNION SELECT x COLLATE nocase FROM u";
    assert_invalid(run(&mut tx, text), WRITTEN, at(text, "nocase"));
    let text = "SELECT s COLLATE nocase FROM t UNION SELECT x FROM u \
        UNION ALL SELECT x COLLATE binary FROM u";
    assert_invalid(run(&mut tx, text), WRITTEN, at(text, "binary"));
    // None written: the columns' own, which must agree, under `UNION ALL` too; refused
    // at the later arm's item, or its first table's name for `*`.
    for op in ["UNION", "UNION ALL"] {
        let text = format!("SELECT s FROM t {op} SELECT x FROM u");
        assert_invalid(run(&mut tx, &text), OWN, at(&text, "x"));
        let text = format!("SELECT x FROM u {op} SELECT 'q' FROM u {op} SELECT s FROM t");
        assert_invalid(run(&mut tx, &text), OWN, at(&text, "s"));
        let text = format!("SELECT * FROM t {op} SELECT * FROM u");
        assert_invalid(run(&mut tx, &text), OWN, at(&text, "u"));
    }
    assert_eq!(
        query(&mut tx, "SELECT x FROM u UNION SELECT x FROM u").len(),
        4
    );
    // No column and nothing written: `binary`. A string and a column: the column's.
    assert_eq!(
        query(&mut tx, "SELECT 'a' FROM u UNION SELECT 'A' FROM u"),
        col(&[txt("a"), txt("A")])
    );
    assert_eq!(
        query(&mut tx, "SELECT 'a' FROM t UNION SELECT s FROM t"),
        col(&[txt("a"), txt("B"), N])
    );
    // A sort key of the column takes its settled collation, as a column's own.
    assert_eq!(
        query(
            &mut tx,
            "SELECT s, id FROM t UNION ALL SELECT x COLLATE nocase, id + 10 FROM u \
             ORDER BY s, id"
        ),
        vec![
            vec![N, int(4)],
            vec![txt("a"), int(2)],
            vec![txt("A"), int(5)],
            vec![txt("A"), int(11)],
            vec![txt("B"), int(1)],
            vec![txt("b"), int(3)],
            vec![txt("b"), int(12)],
            vec![txt("B"), int(14)],
            vec![txt("c"), int(13)],
        ]
    );
    // Inside a key, a result column whose collation a `COLLATE` settled is a column of
    // that collation, as it is to a query around the compound in `FROM`: compared with
    // another of a different one it is the comparison's refusal, at the key.
    let text = "SELECT s AS n, x AS m FROM t, u WHERE t.id = u.id         UNION ALL SELECT x COLLATE nocase, x FROM u ORDER BY n = m, n";
    assert_invalid(
        run(&mut tx, text),
        "two columns of different collations compared: write `COLLATE`",
        at(text, "n = m"),
    );
    let around = "SELECT n FROM (SELECT s AS n, x AS m FROM t, u WHERE t.id = u.id         UNION ALL SELECT x COLLATE nocase, x FROM u) w WHERE n = m";
    assert_invalid(
        run(&mut tx, around),
        "two columns of different collations compared: write `COLLATE`",
        at(around, "n = m"),
    );
    let text = "SELECT s COLLATE nocase AS n, s COLLATE binary AS m FROM t         UNION ALL SELECT x, x FROM u ORDER BY n = m";
    assert_invalid(
        run(&mut tx, text),
        "two columns of different collations compared: write `COLLATE`",
        at(text, "n = m"),
    );
    // A `COLLATE` written in the key decides.
    assert_eq!(
        query(
            &mut tx,
            "SELECT s AS n, x AS m FROM t, u WHERE t.id = u.id UNION ALL              SELECT x COLLATE nocase, x FROM u ORDER BY (n = m COLLATE binary) DESC, n, m"
        )
        .len(),
        8
    );
    // And an `IN` around the compound compares by it: `nocase`, from the second arm.
    assert_eq!(
        query(
            &mut tx,
            "SELECT id FROM u WHERE id = 1 \
             AND 'A' IN (SELECT 'q' FROM t UNION SELECT s FROM t WHERE id < 3)"
        ),
        col(&[int(1)])
    );
}

#[test]
fn the_order_of_the_refusals() {
    let (_c, _magoi, db) = setup("sql_union_refusals");
    let mut tx = db.begin().unwrap();
    use union::{COUNTS, OWN, TYPES};
    // The walk first: each arm's parts, then its forms, from left to right; then the
    // tail's forms.
    let text = "SELECT nope FROM t UNION SELECT a REGEXP 'x' FROM t";
    assert_unsupported(run(&mut tx, text), "REGEXP", Some(at(text, "a REGEXP 'x'")));
    let text = "SELECT a REGEXP 'x' FROM t UNION SELECT a FROM t FULL JOIN u ON TRUE";
    assert_unsupported(run(&mut tx, text), "REGEXP", Some(at(text, "a REGEXP 'x'")));
    let text = "SELECT a FROM t FULL JOIN u ON TRUE UNION SELECT a REGEXP 'x' FROM t";
    assert_unsupported(run(&mut tx, text), "FULL JOIN", Some(first(text, "u")));
    let text = "SELECT nope FROM t UNION SELECT a FROM t ORDER BY 1";
    assert_unsupported(
        run(&mut tx, text),
        "a column's position in ORDER BY",
        Some(at(text, "1")),
    );
    // A `HAVING` on an arm that groups nothing, by that arm's walk.
    let text = "SELECT a FROM t UNION SELECT a FROM t HAVING a > 1";
    assert_invalid(
        run(&mut tx, text),
        "`HAVING` in a query with no `GROUP BY` and no aggregate in its select items",
        at(text, "a > 1"),
    );
    // An aggregate in a sort key, whether or not an arm groups.
    for text in [
        "SELECT a FROM t UNION SELECT b FROM u ORDER BY count(*)",
        "SELECT count(*) FROM t UNION SELECT count(*) FROM u ORDER BY count(*)",
    ] {
        assert_invalid(
            run(&mut tx, text),
            "an aggregate function in the ORDER BY of a UNION",
            at(text, "count(*)"),
        );
    }
    // Then each arm planned whole, from left to right.
    let text = "SELECT a, b FROM t UNION SELECT nope FROM u";
    assert_name(run(&mut tx, text), NameError::NoColumn, "b", at(text, "b"));
    let text = "SELECT a FROM t UNION SELECT a, nope FROM u";
    assert_name(run(&mut tx, text), NameError::NoColumn, "a", at(text, "a"));
    // Then the counts, before any type.
    let text = "SELECT 1 FROM t UNION SELECT 1.5 FROM u UNION SELECT 1, 2 FROM t";
    assert_invalid(run(&mut tx, text), COUNTS, at(text, "t"));
    // Then each column from left to right, its type and then its collation.
    let text = "SELECT s, 1 FROM t UNION SELECT x, 1.5 FROM u";
    assert_invalid(run(&mut tx, text), OWN, at(text, "x"));
    let text = "SELECT 1, s FROM t UNION SELECT 1.5, x FROM u";
    assert!(matches!(
        run(&mut tx, text),
        Err(Error::Type { what: TYPES, .. })
    ));
    let text = "SELECT s FROM t UNION SELECT x FROM u UNION SELECT 1 FROM u";
    match run(&mut tx, text).unwrap_err() {
        Error::Type { what, span, .. } => assert_eq!((what, span), (TYPES, at(text, "1"))),
        err => panic!("{err:?}"),
    }
    // Then the tail.
    let text = "SELECT s FROM t UNION SELECT x FROM u ORDER BY nope";
    assert_invalid(run(&mut tx, text), OWN, at(text, "x"));
    let text = "SELECT a FROM t UNION SELECT b FROM u ORDER BY nope LIMIT -1";
    assert_name(
        run(&mut tx, text),
        NameError::NoColumn,
        "nope",
        at(text, "nope"),
    );
    let text = "SELECT a FROM t UNION SELECT b FROM u LIMIT -1";
    assert_invalid(run(&mut tx, text), "`LIMIT` is below zero", at(text, "-1"));
}

#[test]
fn the_tail_reads_the_result_row() {
    let (_c, _magoi, db) = setup("sql_union_tail");
    let mut tx = db.begin().unwrap();
    // A key that is a result column, NULL first.
    assert_eq!(
        query(&mut tx, "SELECT a FROM t UNION SELECT b FROM u ORDER BY a"),
        col(&[N, int(1), int(2), int(3)])
    );
    assert_eq!(
        query(
            &mut tx,
            "SELECT a FROM t UNION SELECT b FROM u ORDER BY a DESC"
        ),
        col(&[int(3), int(2), int(1), N])
    );
    // An expression over two result columns.
    assert_eq!(
        query(
            &mut tx,
            "SELECT id, a FROM t UNION ALL SELECT id, b FROM u ORDER BY a * 10 + id DESC LIMIT 3"
        ),
        vec![
            vec![int(4), int(3)],
            vec![int(3), int(3)],
            vec![int(1), int(3)]
        ]
    );
    // A `COLLATE` in a key, and the column's own after it.
    assert_eq!(
        query(
            &mut tx,
            "SELECT x FROM u UNION ALL SELECT s COLLATE binary FROM t \
             ORDER BY x COLLATE nocase, x"
        ),
        col(&[
            N,
            txt("A"),
            txt("A"),
            txt("a"),
            txt("B"),
            txt("B"),
            txt("b"),
            txt("b"),
            txt("c"),
        ])
    );
    // A column named by its text, in quotes; an alias is the plain way.
    assert_eq!(
        query(
            &mut tx,
            r#"SELECT a + 1 FROM t UNION SELECT b FROM u ORDER BY "a + 1""#
        ),
        col(&[N, int(1), int(2), int(3), int(4)])
    );
    let text = "SELECT a + 1 FROM t UNION SELECT b FROM u ORDER BY a + 1";
    assert_name(run(&mut tx, text), NameError::NoColumn, "a", at(text, "a"));
    // A name finds a result column inside any key, there being no column before it.
    assert_eq!(
        query(
            &mut tx,
            "SELECT a AS n FROM t UNION SELECT b FROM u ORDER BY coalesce(n, 0) - n * 2"
        ),
        col(&[N, int(3), int(2), int(1)])
    );
    // A constant key orders nothing: the rows as given.
    assert_eq!(
        query(
            &mut tx,
            "SELECT a FROM t UNION SELECT b FROM u ORDER BY 'k', 1 + 1"
        ),
        col(&[int(3), int(1), N, int(2)])
    );
    // The first arm names the columns; a later arm's name, an alias's column and a
    // qualified name find none (SQLite takes all three).
    let text = "SELECT a AS n FROM t UNION SELECT b FROM u ORDER BY b";
    assert_name(run(&mut tx, text), NameError::NoColumn, "b", at(text, "b"));
    let text = "SELECT a AS n FROM t UNION SELECT b FROM u ORDER BY a";
    assert_name(run(&mut tx, text), NameError::NoColumn, "a", at(text, "a"));
    let text = "SELECT a FROM t UNION SELECT b FROM u ORDER BY t.a";
    assert_name(run(&mut tx, text), NameError::NoTable, "t", at(text, "t"));
    // Two result columns of one name, where a key names one.
    let text = "SELECT a, a FROM t UNION SELECT b, id FROM u ORDER BY a";
    assert_name(run(&mut tx, text), NameError::Ambiguous, "a", at(text, "a"));
    let text = "SELECT a, a FROM t UNION SELECT b, id FROM u ORDER BY a + 1";
    assert_name(run(&mut tx, text), NameError::Ambiguous, "a", at(text, "a"));
    // The window, with keys and without: with none, the first rows given.
    for (text, rows) in [
        (
            "SELECT a FROM t UNION SELECT b FROM u LIMIT 2",
            col(&[int(3), int(1)]),
        ),
        (
            "SELECT a FROM t UNION SELECT b FROM u LIMIT 2 OFFSET 1",
            col(&[int(1), N]),
        ),
        (
            "SELECT a FROM t UNION SELECT b FROM u LIMIT 9 OFFSET 2",
            col(&[N, int(2)]),
        ),
        (
            "SELECT a FROM t UNION SELECT b FROM u ORDER BY a LIMIT 2 OFFSET 1",
            col(&[int(1), int(2)]),
        ),
        (
            "SELECT a FROM t UNION ALL SELECT b FROM u LIMIT 3 OFFSET 4",
            col(&[N, int(1), int(2)]),
        ),
        (
            "SELECT a FROM t UNION ALL SELECT b FROM u ORDER BY a DESC LIMIT 2 OFFSET 3",
            col(&[int(2), int(1)]),
        ),
        ("SELECT a FROM t UNION SELECT b FROM u LIMIT 0", vec![]),
        (
            "SELECT a FROM t UNION SELECT b FROM u ORDER BY a LIMIT 0 OFFSET 1",
            vec![],
        ),
    ] {
        assert_eq!(query(&mut tx, text), rows, "{text}");
    }
}

#[test]
fn parameters_are_numbered_by_the_text() {
    let (_c, _magoi, db) = setup("sql_union_params");
    let mut tx = db.begin().unwrap();
    let text = "SELECT a + ? AS v FROM t WHERE id = ? UNION ALL SELECT b + ? FROM u \
        WHERE id = ? ORDER BY v + ? DESC LIMIT ?";
    let params = Params::positional([10, 1, 100, 2, 0, 5].map(int));
    assert_eq!(
        query_with(&mut tx, text, &params),
        col(&[int(102), int(13)])
    );
    let text = "SELECT ?2 FROM u WHERE id = ?1 UNION SELECT ?3 FROM t LIMIT ?1";
    let params = Params::positional([1, 7, 8].map(int));
    assert_eq!(query_with(&mut tx, text, &params), col(&[int(7)]));
}

#[test]
fn a_limit_alone_stops_the_read() {
    let (_c, _magoi, db) = setup("sql_union_reads");
    let mut tx = db.begin().unwrap();
    note::take();
    // Three rows of `t`, and nothing of `u`.
    assert_eq!(
        query(&mut tx, "SELECT a FROM t UNION ALL SELECT b FROM u LIMIT 3").len(),
        3
    );
    assert_eq!(note::take(), (0, 3));
    // A plain `UNION`'s first two rows given are `t`'s first two.
    assert_eq!(
        query(&mut tx, "SELECT a FROM t UNION SELECT b FROM u LIMIT 2").len(),
        2
    );
    assert_eq!(note::take(), (0, 2));
    // None of the second arm's subqueries is run.
    note::runs();
    assert_eq!(
        query(
            &mut tx,
            "SELECT a FROM t UNION ALL SELECT (SELECT max(b) FROM u) FROM u LIMIT 5"
        )
        .len(),
        5
    );
    assert_eq!(note::runs(), 0);
    assert_eq!(note::take(), (0, 5));
    // `LIMIT 0` reads nothing.
    assert!(query(&mut tx, "SELECT a FROM t UNION SELECT b FROM u LIMIT 0").is_empty());
    assert_eq!(note::take(), (0, 0));
    // With keys, or with no `LIMIT`, every arm is read whole.
    query(
        &mut tx,
        "SELECT a FROM t UNION ALL SELECT b FROM u ORDER BY a LIMIT 1",
    );
    assert_eq!(note::take(), (0, 9));
    query(&mut tx, "SELECT a FROM t UNION SELECT b FROM u");
    assert_eq!(note::take(), (0, 9));
}

#[test]
fn arms_of_every_kind() {
    let (_c, _magoi, db) = setup("sql_union_kinds");
    let mut tx = db.begin().unwrap();
    // A join.
    assert_eq!(
        query(
            &mut tx,
            "SELECT t.id AS l, u.id AS r FROM t JOIN u ON t.a = u.b \
             UNION SELECT id, id FROM u ORDER BY l, r"
        ),
        [(1, 1), (1, 4), (2, 1), (2, 2), (3, 3), (3, 4), (4, 4)]
            .map(|(a, b)| vec![int(a), int(b)])
            .to_vec()
    );
    // Arms that group, and a key over a result column named by an alias.
    assert_eq!(
        query(
            &mut tx,
            "SELECT a, count(*) AS c FROM t GROUP BY a \
             UNION ALL SELECT b, count(*) FROM u GROUP BY b ORDER BY a, c"
        ),
        vec![
            vec![N, int(1)],
            vec![N, int(2)],
            vec![int(1), int(1)],
            vec![int(1), int(1)],
            vec![int(2), int(1)],
            vec![int(3), int(1)],
            vec![int(3), int(2)],
        ]
    );
    assert_eq!(
        query(
            &mut tx,
            "SELECT count(*) FROM t UNION SELECT count(*) FROM u UNION SELECT 5 FROM u"
        ),
        col(&[int(5), int(4)])
    );
    // `SELECT DISTINCT` arms.
    assert_eq!(
        query(
            &mut tx,
            "SELECT DISTINCT a FROM t UNION ALL SELECT DISTINCT b FROM u ORDER BY a"
        ),
        col(&[N, N, int(1), int(1), int(2), int(3), int(3)])
    );
    // A system table, whose TEXT columns are `binary`.
    assert_eq!(
        query(
            &mut tx,
            "SELECT name FROM system.tables WHERE schema = '' UNION SELECT 'zz' FROM u \
             UNION SELECT x FROM u WHERE id = 3 ORDER BY name"
        ),
        col(&[txt("c"), txt("t"), txt("ti"), txt("u"), txt("zz")])
    );
    // A subquery in `FROM`, which is how an arm is cut.
    assert_eq!(
        query(
            &mut tx,
            "SELECT a FROM (SELECT a FROM t ORDER BY a LIMIT 3) z \
             UNION ALL SELECT b FROM u WHERE b > 2"
        ),
        col(&[N, N, int(1), int(3)])
    );
    // Subqueries in the arms' `WHERE`s.
    assert_eq!(
        query(
            &mut tx,
            "SELECT id FROM t WHERE a IN (SELECT b FROM u) \
             UNION SELECT id FROM u WHERE id > (SELECT max(id) FROM t) - 2 ORDER BY id"
        ),
        col(&[int(1), int(2), int(3), int(4)])
    );
    // An arm through an index, against the same on a table with none.
    for table in ["t", "ti"] {
        assert_eq!(
            query(
                &mut tx,
                &format!(
                    "SELECT id FROM {table} WHERE a = 3 UNION SELECT id FROM {table} \
                     WHERE a IS NULL UNION ALL SELECT id FROM {table} WHERE s = 'b'"
                )
            ),
            col(&[int(1), int(3), int(4), int(5), int(1), int(3)]),
            "{table}"
        );
    }
}

/// A collation the handle lacks (section 4): `NoCollation` where the column is first
/// compared, for a plain `UNION` at the first arm's item, or its first table's name for a
/// column of `*`, and for a sort key at the key; a `UNION ALL` with no key compares
/// nothing, and runs.
#[test]
fn a_collation_the_handle_lacks() {
    let (_c, _magoi, db) = setup("sql_union_lacks");
    let lacking = Db::with_collations(db.partition(), Collations::new().without("nocase"));
    let mut tx = lacking.unwrap().begin().unwrap();
    for (text, span) in [
        (
            "SELECT s FROM t UNION SELECT s FROM ti",
            first("SELECT s FROM t UNION SELECT s FROM ti", "s"),
        ),
        (
            "SELECT * FROM t UNION SELECT * FROM ti",
            first("SELECT * FROM t UNION SELECT * FROM ti", "t"),
        ),
        (
            "SELECT s FROM t UNION ALL SELECT s FROM ti ORDER BY s",
            at("SELECT s FROM t UNION ALL SELECT s FROM ti ORDER BY s", "s"),
        ),
    ] {
        assert_name(run(&mut tx, text), NameError::NoCollation, "nocase", span);
    }
    assert_eq!(
        query(&mut tx, "SELECT s FROM t UNION ALL SELECT s FROM ti").len(),
        10
    );
}

#[test]
fn the_plan_of_a_compound() {
    let (_c, _magoi, db) = setup("sql_union_plan");
    let tx = db.begin().unwrap();
    // `once`: the arms up to the one after the last plain `UNION`.
    for (ops, once) in [
        (&["UNION ALL"][..], 0),
        (&["UNION"], 2),
        (&["UNION", "UNION ALL"], 2),
        (&["UNION ALL", "UNION"], 3),
        (&["UNION ALL", "UNION ALL"], 0),
        (&["UNION ALL", "UNION", "UNION ALL"], 3),
        (&["UNION", "UNION ALL", "UNION ALL", "UNION"], 5),
    ] {
        let mut text = String::from("SELECT a FROM t");
        for op in ops {
            text.push_str(&format!(" {op} SELECT b FROM u"));
        }
        let plan = compound(&tx, &text);
        assert_eq!(
            (plan.arms.len(), plan.once),
            (ops.len() + 1, once),
            "{text}"
        );
        // The collations compared by: one a column where rows are compared.
        assert_eq!(plan.by.len(), if once == 0 { 0 } else { 1 }, "{text}");
    }
    let plan = compound(
        &tx,
        "SELECT s, a FROM t UNION SELECT x COLLATE nocase, b FROM u ORDER BY a LIMIT 2",
    );
    assert_eq!(plan.by, [Some("nocase".to_string()), None]);
    assert_eq!(plan.output[0].ty, Some(Type::Text));
    assert_eq!(plan.order.len(), 1);
    assert!(plan.window.is_some());
    // An arm has no tail of its own.
    for arm in &plan.arms {
        assert!(
            matches!(arm, Node::Query { order, window: None, .. } if order.is_empty()),
            "{arm:?}"
        );
    }
}
