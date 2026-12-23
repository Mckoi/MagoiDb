//! The text of a plan (`docs/sql-explain-plan.md`, sections 4 to 6 and 11, `explain`), by
//! hand, each text asserted whole: every line of section 4's tables, each `Ids`, a range
//! of each shape of section 6, a made read and a lookup of each `Form`, joins and their
//! fills, groups, `DISTINCT`, compounds, subqueries of each form and their captured
//! values, the writes and the schema statements, literals and names; and the new reads'
//! lines (`docs/sql-new-reads-plan.md`, section 18).

use super::joins::{given, without_spans};
use super::support::{
    Sim, assert_name, assert_unsupported, at, check_text, query, run, setup_tables,
};
use crate::model::tables::{Tx, Type, Value};
use crate::sql::exec::note;
use crate::sql::plan::{Choices, Reads};
use crate::sql::{self, Error, NameError, ParameterError, Params};

/// The tables the tests read: `t` and `u` with indexes, `w` with its key alone, and a
/// table whose names need quotes.
fn setup(tx: &mut Tx<Sim>) {
    for text in [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b TEXT COLLATE nocase, c INTEGER, \
            r REAL, x BLOB)",
        "CREATE INDEX t_ac ON t (a, c)",
        "CREATE INDEX t_b ON t (b)",
        "CREATE TABLE u (id INTEGER PRIMARY KEY, k INTEGER, n TEXT, v REAL)",
        "CREATE INDEX u_k ON u (k)",
        "CREATE TABLE w (id INTEGER PRIMARY KEY, k INTEGER)",
        "CREATE TABLE \"my t\" (\"a b\" INTEGER, \"x\"\"y\" TEXT, \"Z\" INTEGER)",
        "CREATE INDEX \"my index\" ON \"my t\" (\"a b\")",
        "INSERT INTO t VALUES (1, 1, 'a', 1, 1.0, x'01'), (2, 2, 'B', 2, 2.0, NULL)",
        "INSERT INTO u VALUES (1, 1, 'a', 1.0), (2, 2, 'b', 2.5)",
        "INSERT INTO w VALUES (1, 1)",
    ] {
        run(tx, text).unwrap();
    }
}

/// The text of `text`'s plan in `tx`, checked as the oracles check every plan.
#[track_caller]
fn text_of(tx: &Tx<Sim>, text: &str) -> String {
    // Under `Rewrites::Merges`, a subquery written as it is run for each row: the forms the
    // rule makes joins are pinned in `sqltests/explain/subjoins.sqltest` and `sub_joins`
    // (`docs/sql-subquery-joins-plan.md`, section 18).
    let prepared = sql::prepare(text).unwrap();
    let merges = crate::sql::plan::Choices {
        rewrites: crate::sql::plan::Rewrites::Merges,
        ..crate::sql::plan::Choices::default()
    };
    let plan = sql::create_plan_with(tx, &prepared, &Params::new(), &merges)
        .unwrap_or_else(|err| panic!("{text}: {err:?}"));
    let checked = check_text(&plan);
    assert_eq!(plan.to_string(), checked, "{text}");
    checked
}

/// Asserts each statement's text, its lines given in order.
#[track_caller]
fn assert_texts(tx: &Tx<Sim>, cases: &[(&str, &[&str])]) {
    for (text, lines) in cases {
        assert_eq!(text_of(tx, text), lines.join("\n"), "\n{text}");
    }
}

/// Asserts each join's text, its loops' order and its reads given.
#[track_caller]
fn assert_joins(tx: &Tx<Sim>, cases: &[(&str, &[usize], Reads, &[&str])]) {
    for (text, order, reads, lines) in cases {
        let choices: Choices = given(order, *reads);
        let plan = super::support::plan_with(tx, text, &choices);
        assert_eq!(check_text(&plan), lines.join("\n"), "\n{text}");
    }
}

/// The lines `EXPLAIN <text>` gives through `execute`, each row's one value.
#[track_caller]
fn explained(tx: &mut Tx<Sim>, text: &str) -> Vec<String> {
    let result = run(tx, &format!("EXPLAIN {text}")).unwrap_or_else(|err| panic!("{err:?}"));
    assert_eq!(result.columns(), ["plan"], "{text}");
    assert_eq!(result.types(), [Some(Type::Text)], "{text}");
    assert_eq!(result.rows_changed(), 0, "{text}");
    (result.rows().iter())
        .map(|row| match row.as_slice() {
            [Value::Text(line)] => line.clone(),
            other => panic!("{text}: {other:?}"),
        })
        .collect()
}

/// `EXPLAIN` through `execute` (sections 7 and 8): one TEXT column, `plan`, a row a line,
/// the lines `create_plan`'s `Display` form gives for the statement alone and for the
/// `EXPLAIN`; the plan of an `EXPLAIN` marked in its `Debug` form.
#[test]
fn explain_gives_the_lines() {
    let (_c, _magoi, db) = setup_tables("sql_explain_execute");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    for text in [
        "SELECT u.id FROM u JOIN t ON t.a = u.k WHERE u.v > 1.0 ORDER BY u.id LIMIT 3",
        "SELECT id FROM u WHERE k IN (SELECT k FROM w) UNION SELECT id FROM t",
        "UPDATE u SET v = 0.0 WHERE k = 3",
        "CREATE INDEX u_v ON u (v)",
    ] {
        let lines = explained(&mut tx, text);
        assert_eq!(lines.join("\n"), text_of(&tx, text), "{text}");
        let prepared = sql::prepare(&format!("EXPLAIN {text}")).unwrap();
        let plan = sql::create_plan(&tx, &prepared, &Params::new()).unwrap();
        assert_eq!(plan.to_string(), lines.join("\n"), "{text}");
        let alone = sql::create_plan(&tx, &sql::prepare(text).unwrap(), &Params::new()).unwrap();
        // The same plan but for its spans, which are of each whole text.
        assert_eq!(
            without_spans(&plan),
            format!("Explain({})", without_spans(&alone))
        );
    }
}

/// `EXPLAIN` runs nothing (section 7): no row read by id or walked, no subquery run, and
/// a write, a schema statement among them, changes nothing; what only a run finds is not
/// found.
#[test]
fn explain_runs_nothing() {
    let (_c, _magoi, db) = setup_tables("sql_explain_runs_nothing");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let read = |tx: &mut Tx<Sim>| {
        [
            "SELECT * FROM t",
            "SELECT * FROM u",
            "SELECT * FROM w",
            "SELECT * FROM system.tables",
            "SELECT * FROM system.indexes",
        ]
        .map(|text| query(tx, text))
    };
    let before = read(&mut tx);
    note::take();
    note::runs();
    for text in [
        "SELECT id, (SELECT max(k) FROM w) FROM u WHERE k IN (SELECT k FROM w) \
            AND EXISTS (SELECT 1 FROM t WHERE t.a = u.k)",
        "SELECT d.c FROM (SELECT k AS c FROM u) AS d WHERE d.c = (SELECT max(k) FROM w)",
        "SELECT t.id FROM t JOIN u ON u.k = t.a WHERE t.id = 1",
        "SELECT id FROM t WHERE a = 1 ORDER BY c LIMIT 1",
        "SELECT 1 / 0 FROM t",
        "INSERT INTO w VALUES (1, 1)",
        "INSERT INTO w SELECT id + 10, k FROM w",
        "UPDATE u SET k = (SELECT max(k) FROM w) WHERE k IN (SELECT k FROM w)",
        "DELETE FROM t",
        "DELETE FROM u WHERE k = 1",
        "CREATE TABLE z (a INTEGER)",
        "DROP TABLE w",
        "CREATE INDEX t_c ON t (c)",
        "DROP INDEX u_k",
    ] {
        assert!(!explained(&mut tx, text).is_empty(), "{text}");
        assert_eq!(note::take(), (0, 0), "{text}");
        assert_eq!(note::runs(), 0, "{text}");
    }
    assert_eq!(read(&mut tx), before);
    // An explained `DELETE` leaves the rows, read after it.
    assert_eq!(explained(&mut tx, "DELETE FROM w")[0], "delete from w");
    assert_eq!(query(&mut tx, "SELECT id FROM w"), [[Value::Integer(1)]]);
    // What a run alone finds: a value that cannot be computed, a key broken.
    assert!(matches!(
        run(&mut tx, "SELECT 1 / 0 FROM t"),
        Err(Error::Evaluation { .. })
    ));
    assert!(run(&mut tx, "INSERT INTO w VALUES (1, 1)").is_err());
}

/// What the planner refuses under `EXPLAIN` (section 7): the statement's error, its span
/// in the whole text, past the word; a parameter's value shown, one missing and one not
/// used refused; a statement the layer does not run, as without the word.
#[test]
fn explain_refuses_as_its_statement() {
    let (_c, _magoi, db) = setup_tables("sql_explain_refusals");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let text = "EXPLAIN SELECT nope FROM u";
    assert_name(
        run(&mut tx, text),
        NameError::NoColumn,
        "nope",
        at(text, "nope"),
    );
    let text = "EXPLAIN SELECT id FROM t WHERE a = 'x'";
    match run(&mut tx, text) {
        Err(Error::Type { span, .. }) => assert_eq!(span, at(text, "a = 'x'")),
        other => panic!("{other:?}"),
    }
    let text = "EXPLAIN SELECT id FROM t WHERE count(*) > 1";
    match run(&mut tx, text) {
        Err(Error::Invalid { span, .. }) => assert_eq!(span, at(text, "count(*)")),
        other => panic!("{other:?}"),
    }
    assert_unsupported(
        run(&mut tx, "EXPLAIN COMMIT"),
        "COMMIT: whoever began the transaction commits it, and no statement does",
        None,
    );
    assert_unsupported(
        run(&mut tx, "EXPLAIN ALTER TABLE t RENAME TO u"),
        "ALTER TABLE ... RENAME",
        None,
    );
    assert!(matches!(
        run(&mut tx, "EXPLAIN EXPLAIN SELECT id FROM t"),
        Err(Error::Parse(_))
    ));
    // Parameters: a value shown, a missing one and one not used refused.
    let text = "EXPLAIN SELECT id FROM u WHERE k = ? AND n = :n";
    let prepared = sql::prepare(text).unwrap();
    let params = Params::positional([Value::Integer(7)]).named(":n", Value::text("a"));
    let result = sql::execute(&mut tx, &prepared, &params).unwrap();
    assert_eq!(
        result.rows(),
        [
            [Value::text("search u")],
            [Value::text("  index u_k: k = 7")],
            [Value::text("  columns: id, n")],
            [Value::text("  filter: n COLLATE binary = 'a'")],
            [Value::text("output: id INTEGER = id")],
        ]
    );
    match sql::execute(&mut tx, &prepared, &Params::positional([Value::Integer(7)])) {
        Err(Error::Parameter {
            kind: ParameterError::NoValue,
            name,
            span,
        }) => assert_eq!((name.as_str(), span), (":n", Some(at(text, ":n")))),
        other => panic!("{other:?}"),
    }
    let unused = params.clone().named(":m", Value::Integer(1));
    match sql::execute(&mut tx, &prepared, &unused) {
        Err(Error::Parameter {
            kind: ParameterError::Unused,
            name,
            ..
        }) => assert_eq!(name, ":m"),
        other => panic!("{other:?}"),
    }
    // A schema statement refuses any value, after its own refusals.
    let create = sql::prepare("EXPLAIN CREATE TABLE z (a INTEGER)").unwrap();
    assert!(matches!(
        sql::execute(&mut tx, &create, &Params::positional([Value::Integer(1)])),
        Err(Error::Parameter {
            kind: ParameterError::Unused,
            ..
        })
    ));
}

/// A plan's `Display` form: its lines joined by a line feed, none after the last.
#[test]
fn display_is_the_lines() {
    let (_c, _magoi, db) = setup_tables("sql_explain_display");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let prepared = sql::prepare("SELECT id FROM t WHERE r > 1.5").unwrap();
    let plan = sql::create_plan(&tx, &prepared, &Params::new()).unwrap();
    let text = plan.to_string();
    assert_eq!(
        text,
        "scan t\n  columns: id, r\n  filter: r > 1.5\noutput: id INTEGER = id"
    );
    assert!(!text.ends_with('\n'));
    assert_eq!(
        text.lines().collect::<Vec<_>>(),
        sql::explain::lines(&plan.0, false)
    );
    // What an `EXPLAIN` gives: one TEXT column, `plan`, and a row a line.
    let result = sql::explain::result(&plan.0, false);
    assert_eq!(result.columns(), ["plan"]);
    assert_eq!(result.types(), [Some(Type::Text)]);
    let rows: Vec<Vec<Value>> = text.lines().map(|l| vec![Value::text(l)]).collect();
    assert_eq!(result.rows(), rows);
    assert_eq!(result.rows_changed(), 0);
}

/// A read of one table: a scan, an index's ranges of each shape (section 6), `nothing`
/// and `all`, each `Ids`, a `LIKE`'s stem, a filter left, a system table, an alias.
#[test]
fn a_read_of_one_table() {
    let (_c, _magoi, db) = setup_tables("sql_explain_one_table");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    assert_texts(
        &tx,
        &[
            (
                "SELECT id FROM t WHERE r > 1.5",
                &[
                    "scan t",
                    "  columns: id, r",
                    "  filter: r > 1.5",
                    "output: id INTEGER = id",
                ],
            ),
            (
                "SELECT id FROM t",
                &["scan t", "  columns: id", "output: id INTEGER = id"],
            ),
            (
                "SELECT x.id FROM t AS x",
                &["scan t AS x", "  columns: id", "output: id INTEGER = id"],
            ),
            // Points: a unique key's, and two columns of an index.
            (
                "SELECT a FROM t WHERE id = 3",
                &[
                    "search t",
                    "  index t_pkey: id = 3",
                    "  columns: a",
                    "output: a INTEGER = a",
                ],
            ),
            (
                "SELECT id FROM t WHERE a = 5 AND c >= 1 AND c <= 9",
                &[
                    "search t",
                    "  index t_ac: a = 5 AND c >= 1 AND c <= 9",
                    "  columns: id",
                    "output: id INTEGER = id",
                ],
            ),
            // Points and an excluded bound after them; several ranges.
            (
                "SELECT id FROM t WHERE a IN (1, 2) AND c > 4",
                &[
                    "search t",
                    "  index t_ac: (a = 1 AND c > 4) OR (a = 2 AND c > 4)",
                    "  columns: id",
                    "output: id INTEGER = id",
                ],
            ),
            (
                "SELECT id FROM t WHERE a IN (3, 1, 2)",
                &[
                    "search t",
                    "  index t_ac: a = 1 OR a = 2 OR a = 3",
                    "  columns: id",
                    "output: id INTEGER = id",
                ],
            ),
            // A range with no lower bound starts after the NULLs.
            (
                "SELECT id FROM t WHERE a < 10",
                &[
                    "search t",
                    "  index t_ac: a > NULL AND a < 10",
                    "  columns: id",
                    "output: id INTEGER = id",
                ],
            ),
            (
                "SELECT id FROM t WHERE a = 2 AND c < 10",
                &[
                    "search t",
                    "  index t_ac: a = 2 AND c > NULL AND c < 10",
                    "  columns: id",
                    "output: id INTEGER = id",
                ],
            ),
            (
                "SELECT id FROM t WHERE a IS NULL",
                &[
                    "search t",
                    "  index t_ac: a IS NULL",
                    "  columns: id",
                    "output: id INTEGER = id",
                ],
            ),
            (
                "SELECT id FROM t WHERE a IS NOT NULL",
                &[
                    "search t",
                    "  index t_ac: a > NULL",
                    "  columns: id",
                    "output: id INTEGER = id",
                ],
            ),
            (
                "SELECT id FROM t WHERE a >= 7",
                &[
                    "search t",
                    "  index t_ac: a >= 7",
                    "  columns: id",
                    "output: id INTEGER = id",
                ],
            ),
            (
                "SELECT id FROM t WHERE a IN ()",
                &[
                    "search t",
                    "  index t_ac: nothing",
                    "  columns: id",
                    "output: id INTEGER = id",
                ],
            ),
            // A row bound, keyset paging: the columns from there as a row.
            (
                "SELECT id FROM t WHERE (a, c) > (1, 2)",
                &[
                    "search t",
                    "  index t_ac: (a, c) > (1, 2)",
                    "  columns: id",
                    "output: id INTEGER = id",
                ],
            ),
            (
                "SELECT id FROM t WHERE (a, c) >= (1, 2) AND (a, c) < (1, 9)",
                &[
                    "search t",
                    "  index t_ac: a = 1 AND c >= 2 AND c < 9",
                    "  columns: id, a, c",
                    "  filter: (a, c) < (1, 9)",
                    "output: id INTEGER = id",
                ],
            ),
            (
                "SELECT id FROM t WHERE (a, c) IN ((1, 2), (3, 4))",
                &[
                    "search t",
                    "  index t_ac: (a = 1 AND c = 2) OR (a = 3 AND c = 4)",
                    "  columns: id",
                    "output: id INTEGER = id",
                ],
            ),
            (
                "SELECT id FROM t WHERE (a, c) BETWEEN (1, 2) AND (3, 4)",
                &[
                    "search t",
                    "  index t_ac: (a, c) >= (1, 2) AND (a, c) <= (3, 4)",
                    "  columns: id, a, c",
                    "  filter: (a, c) BETWEEN (1, 2) AND (3, 4)",
                    "output: id INTEGER = id",
                ],
            ),
            // A `LIKE`'s stem: the range, and the `LIKE` left in the filter.
            (
                "SELECT id FROM t WHERE b LIKE 'ab%'",
                &[
                    "search t",
                    "  index t_b: b >= 'ab' AND b < 'ac'",
                    "  columns: id, b",
                    "  filter: b LIKE 'ab%' COLLATE nocase",
                    "output: id INTEGER = id",
                ],
            ),
            // What the ranges leave of the `WHERE`.
            (
                "SELECT id FROM t WHERE a = 1 AND r > 0.5",
                &[
                    "search t",
                    "  index t_ac: a = 1",
                    "  columns: id, r",
                    "  filter: r > 0.5",
                    "output: id INTEGER = id",
                ],
            ),
            // Each `Ids`, and the order read from an index whole.
            (
                "SELECT id FROM t WHERE a > 1 ORDER BY a LIMIT 2",
                &[
                    "limit 2",
                    "  sort a",
                    "    search t",
                    "      index t_ac: a > 1",
                    "      ids: index order",
                    "      columns: id, a",
                    "output: id INTEGER = id",
                ],
            ),
            (
                "SELECT id FROM t WHERE a > 1 ORDER BY a DESC, c DESC LIMIT 2",
                &[
                    "limit 2",
                    "  sort a DESC, c DESC",
                    "    search t",
                    "      index t_ac: a > 1",
                    "      ids: reverse index order",
                    "      columns: id, a, c",
                    "output: id INTEGER = id",
                ],
            ),
            (
                "SELECT id FROM t WHERE a > 1 ORDER BY r LIMIT 2 OFFSET 3",
                &[
                    "limit 2 offset 3",
                    "  sort r",
                    "    search t",
                    "      index t_ac: a > 1",
                    "      ids: sorted",
                    "      columns: id, r",
                    "output: id INTEGER = id",
                ],
            ),
            (
                "SELECT id FROM t ORDER BY b DESC LIMIT 2",
                &[
                    "limit 2",
                    "  sort b COLLATE nocase DESC",
                    "    search t",
                    "      index t_b: all",
                    "      ids: reverse index order",
                    "      columns: id, b",
                    "output: id INTEGER = id",
                ],
            ),
            (
                "SELECT id FROM t ORDER BY 1 + id, b",
                &[
                    "sort 1 + id, b COLLATE nocase",
                    "  scan t",
                    "    columns: id, b",
                    "output: id INTEGER = id",
                ],
            ),
            (
                "SELECT id FROM t LIMIT 0",
                &[
                    "limit 0",
                    "  scan t",
                    "    columns: id",
                    "output: id INTEGER = id",
                ],
            ),
            // A system table, with an alias and without.
            (
                "SELECT name FROM system.tables WHERE name > 'a'",
                &[
                    "scan system.tables",
                    "  filter: name COLLATE binary > 'a'",
                    "output: name TEXT = name",
                ],
            ),
            (
                "SELECT s.name FROM system.columns AS s",
                &["scan system.columns AS s", "output: name TEXT = name"],
            ),
            // A key that folds to a constant is not there.
            (
                "SELECT id FROM t WHERE a = 1 + 2 ORDER BY 1 + 1",
                &[
                    "search t",
                    "  index t_ac: a = 3",
                    "  columns: id",
                    "output: id INTEGER = id",
                ],
            ),
            // `SELECT *` shows every column by name.
            (
                "SELECT * FROM w",
                &["scan w", "output: id INTEGER = id, k INTEGER = k"],
            ),
        ],
    );
}

/// Groups, `HAVING`, `DISTINCT`, the row a group shows, and an output of no type.
#[test]
fn groups_and_distinct() {
    let (_c, _magoi, db) = setup_tables("sql_explain_groups");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    assert_texts(
        &tx,
        &[
            (
                "SELECT count(*), sum(r) FROM t",
                &[
                    "group",
                    "  aggregates: count(*), sum(r)",
                    "  scan t",
                    "    columns: r",
                    "output: \"count(*)\" INTEGER = count(*), \"sum(r)\" REAL = sum(r)",
                ],
            ),
            (
                "SELECT b, max(r) FROM t WHERE a > 1 GROUP BY b HAVING count(*) > 1 \
                    ORDER BY b DESC LIMIT 5",
                &[
                    "limit 5",
                    "  having count(*) > 1",
                    "    group by b COLLATE nocase, last first",
                    "      aggregates: max(r), count(*)",
                    "      shows: the row of max(r)",
                    "      search t",
                    "        index t_ac: a > 1",
                    "        ids: sorted",
                    "        columns: b, r",
                    "output: b TEXT = b, \"max(r)\" REAL = max(r)",
                ],
            ),
            (
                "SELECT count(DISTINCT a), min(b), max(b) FROM t",
                &[
                    "group",
                    "  aggregates: count(DISTINCT a), min(b COLLATE nocase), \
                        max(b COLLATE nocase)",
                    "  scan t",
                    "    columns: a, b",
                    "output: \"count(DISTINCT a)\" INTEGER = count(DISTINCT a), \
                        \"min(b)\" TEXT = min(b COLLATE nocase), \
                        \"max(b)\" TEXT = max(b COLLATE nocase)",
                ],
            ),
            (
                "SELECT a, c FROM t GROUP BY a, c",
                &[
                    "group by a, c",
                    "  scan t",
                    "    columns: a, c",
                    "output: a INTEGER = a, c INTEGER = c",
                ],
            ),
            (
                "SELECT DISTINCT a FROM t",
                &[
                    "distinct",
                    "  scan t",
                    "    columns: a",
                    "output: a INTEGER = a",
                ],
            ),
            (
                "SELECT DISTINCT a, b, b COLLATE binary AS bb FROM t ORDER BY a DESC",
                &[
                    "sort a DESC",
                    "  distinct by b COLLATE nocase, bb COLLATE binary",
                    "    scan t",
                    "      columns: a, b",
                    "output: a INTEGER = a, b TEXT = b, bb TEXT = b",
                ],
            ),
            (
                "SELECT NULL AS z, NULL + 1 AS y FROM w",
                &[
                    "scan w",
                    "  columns: none",
                    "output: z NULL = NULL, y INTEGER = NULL",
                ],
            ),
        ],
    );
}

/// Joins (section 4): each step's reading in the loops' order, a lookup of each `Form`
/// with an outer column, a held table through an index, `CROSS JOIN`, a fill, a fill
/// inside a fill with its `before` and its `after`, a subquery and a system table as a
/// source, and a column named from its source's `start`.
#[test]
fn joins() {
    let (_c, _magoi, db) = setup_tables("sql_explain_joins");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let (lookups, held) = (Reads::Lookups, Reads::Held);
    assert_joins(
        &tx,
        &[
            (
                "SELECT t.id, u.id FROM t JOIN u ON u.k = t.a WHERE t.r > 1.0",
                &[0, 1],
                lookups,
                &[
                    "join",
                    "  scan t",
                    "    filter: t.r > 1.0",
                    "  lookup u",
                    "    index u_k, for each outer row: k = t.a",
                    "output: id INTEGER = t.id, id INTEGER = u.id",
                ],
            ),
            // The loops in the other order, the outer table read through an index.
            (
                "SELECT t.id, u.id FROM t JOIN u ON u.k = t.a WHERE u.k > 1",
                &[1, 0],
                lookups,
                &[
                    "join",
                    "  search u",
                    "    index u_k: k > 1",
                    "    ids: sorted",
                    "  lookup t",
                    "    index t_ac, for each outer row: a = u.k",
                    "output: id INTEGER = t.id, id INTEGER = u.id",
                ],
            ),
            (
                "SELECT t.id, u.id FROM t JOIN u ON u.k BETWEEN t.a AND 5",
                &[0, 1],
                lookups,
                &[
                    "join",
                    "  scan t",
                    "  lookup u",
                    "    index u_k, for each outer row: k BETWEEN t.a AND 5",
                    "output: id INTEGER = t.id, id INTEGER = u.id",
                ],
            ),
            (
                "SELECT t.id, u.id FROM t JOIN u ON u.k IN (t.a, 3)",
                &[0, 1],
                lookups,
                &[
                    "join",
                    "  scan t",
                    "  lookup u",
                    "    index u_k, for each outer row: k IN (t.a, 3)",
                    "output: id INTEGER = t.id, id INTEGER = u.id",
                ],
            ),
            // A constant beside an outer column, and a TEXT comparison's collation.
            (
                "SELECT x.id FROM u JOIN t AS x ON x.a = u.k AND x.c > 1 AND x.b = u.n COLLATE nocase",
                &[0, 1],
                lookups,
                &[
                    "join",
                    "  scan u",
                    "  lookup t AS x",
                    "    index t_ac, for each outer row: a = u.k AND c > 1",
                    "    joining: x.b COLLATE nocase = u.n",
                    "output: id INTEGER = x.id",
                ],
            ),
            (
                "SELECT t.id FROM u JOIN t ON t.b = u.n COLLATE nocase",
                &[0, 1],
                lookups,
                &[
                    "join",
                    "  scan u",
                    "  lookup t",
                    "    index t_b, for each outer row: b COLLATE nocase = u.n",
                    "output: id INTEGER = t.id",
                ],
            ),
            // Held: by a scan, and through an index of its own conjuncts.
            (
                "SELECT t.id, u.id FROM t JOIN u ON u.k = t.a AND u.k > 1",
                &[0, 1],
                held,
                &[
                    "join",
                    "  scan t",
                    "  hold u",
                    "    filter: u.k > 1",
                    "    joining: u.k = t.a",
                    "output: id INTEGER = t.id, id INTEGER = u.id",
                ],
            ),
            (
                "SELECT t.id, u.id FROM t JOIN u ON u.k = t.a AND u.k IS NOT NULL",
                &[0, 1],
                Reads::Chosen,
                &[
                    "join",
                    "  scan t",
                    "  hold u",
                    "    index u_k: k > NULL",
                    "    joining: u.k = t.a",
                    "output: id INTEGER = t.id, id INTEGER = u.id",
                ],
            ),
            // A condition copied through an equality (`docs/sql-conditions-plan.md`, section
            // 8): `t.a > 1` from `u.k = t.a AND u.k > 1`, read through `t_ac`, and the
            // outer rows it leaves looked up.
            (
                "SELECT t.id, u.id FROM t JOIN u ON u.k = t.a AND u.k > 1",
                &[0, 1],
                Reads::Chosen,
                &[
                    "join",
                    "  search t",
                    "    index t_ac: a > 1",
                    "    ids: sorted",
                    "  lookup u",
                    "    index u_k, for each outer row: k = t.a",
                    "    filter: u.k > 1",
                    "output: id INTEGER = t.id, id INTEGER = u.id",
                ],
            ),
            (
                "SELECT a.id, b.id FROM w AS a CROSS JOIN w AS b",
                &[0, 1],
                held,
                &[
                    "join",
                    "  scan w AS a",
                    "  hold w AS b",
                    "output: id INTEGER = a.id, id INTEGER = b.id",
                ],
            ),
            // A column named from its source's start, whatever the loops' order.
            (
                "SELECT w.k, u.n, t.b FROM t, u, w",
                &[2, 0, 1],
                held,
                &[
                    "join",
                    "  scan w",
                    "  hold t",
                    "  hold u",
                    "output: k INTEGER = w.k, n TEXT = u.n, b TEXT = t.b",
                ],
            ),
            // A fill with its `before` and its `after`.
            (
                "SELECT t.id, u.id FROM t LEFT JOIN u ON u.k = t.a AND t.r > 1.0 \
                    WHERE u.id IS NULL OR u.v > t.r",
                &[0, 1],
                lookups,
                &[
                    "join",
                    "  scan t",
                    "  fill with NULLs",
                    "    before: t.r > 1.0",
                    "    lookup u",
                    "      index u_k, for each outer row: k = t.a",
                    "    after: u.id IS NULL OR u.v > t.r",
                    "output: id INTEGER = t.id, id INTEGER = u.id",
                ],
            ),
            // A fill inside a fill.
            (
                "SELECT t.id, u.id, w.id FROM t LEFT JOIN u ON u.k = t.a \
                    RIGHT JOIN w ON w.k = t.a",
                &[2, 0, 1],
                lookups,
                &[
                    "join",
                    "  scan w",
                    "  fill with NULLs",
                    "    lookup t",
                    "      index t_ac, for each outer row: a = w.k",
                    "    fill with NULLs",
                    "      lookup u",
                    "        index u_k, for each outer row: k = t.a",
                    "output: id INTEGER = t.id, id INTEGER = u.id, id INTEGER = w.id",
                ],
            ),
            // A subquery in `FROM` and a system table among the sources.
            (
                "SELECT w.id, d.c, s.name FROM w JOIN (SELECT k AS c FROM u) AS d ON d.c = w.k \
                    CROSS JOIN system.tables AS s",
                &[0, 1, 2],
                held,
                &[
                    "join",
                    "  scan w",
                    "  hold (subquery 0) AS d",
                    "    subquery 0, in FROM, run once and held",
                    "      scan u",
                    "      output: c INTEGER = k",
                    "    joining: d.c = w.k",
                    "  hold system.tables AS s",
                    "output: id INTEGER = w.id, c INTEGER = d.c, name TEXT = s.name",
                ],
            ),
        ],
    );
}

/// Compounds (section 4): a plain `UNION` and the collations it compares by, `UNION ALL`,
/// the tail over the result row, each arm a block with its own output.
#[test]
fn compounds() {
    let (_c, _magoi, db) = setup_tables("sql_explain_compounds");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    assert_texts(
        &tx,
        &[
            (
                "SELECT b, id FROM t WHERE a = 1 UNION SELECT n COLLATE nocase, k FROM u \
                    UNION ALL SELECT b, id FROM t ORDER BY b LIMIT 20",
                &[
                    "limit 20",
                    "  sort b COLLATE nocase",
                    "    union, arms 1 to 2 given once by b COLLATE nocase",
                    "      arm 1",
                    "        search t",
                    "          index t_ac: a = 1",
                    "          ids: sorted",
                    "          columns: id, b",
                    "        output: b TEXT = b, id INTEGER = id",
                    "      arm 2",
                    "        scan u",
                    "          columns: k, n",
                    "        output: \"n COLLATE nocase\" TEXT = n, k INTEGER = k",
                    "      arm 3",
                    "        scan t",
                    "          columns: id, b",
                    "        output: b TEXT = b, id INTEGER = id",
                    "output: b TEXT, id INTEGER",
                ],
            ),
            (
                "SELECT id FROM t UNION ALL SELECT id FROM w",
                &[
                    "union all",
                    "  arm 1",
                    "    scan t",
                    "      columns: id",
                    "    output: id INTEGER = id",
                    "  arm 2",
                    "    scan w",
                    "      columns: id",
                    "    output: id INTEGER = id",
                    "output: id INTEGER",
                ],
            ),
            (
                "SELECT id FROM t UNION SELECT id FROM w",
                &[
                    "union, arms 1 to 2 given once",
                    "  arm 1",
                    "    scan t",
                    "      columns: id",
                    "    output: id INTEGER = id",
                    "  arm 2",
                    "    scan w",
                    "      columns: id",
                    "    output: id INTEGER = id",
                    "output: id INTEGER",
                ],
            ),
        ],
    );
}

/// Subqueries (section 5): each form, uncorrelated and correlated; a made read of each
/// `Form` that waits; one named twice written once; a row subquery's columns; captured
/// values one and two levels out, and a captured alias; a subquery in `FROM`; and under
/// `EXISTS` no `output` line.
#[test]
fn subqueries() {
    let (_c, _magoi, db) = setup_tables("sql_explain_subqueries");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // The block of a `max` of `w.k`, a level under its header.
    let max_k = |at: usize, n: usize| {
        let pad = "  ".repeat(at);
        vec![
            format!("{pad}subquery {n}, run at most once"),
            format!("{pad}  group"),
            format!("{pad}    aggregates: max(k)"),
            format!("{pad}    shows: the row of max(k)"),
            format!("{pad}    scan w"),
            format!("{pad}      columns: k"),
            format!("{pad}  output: \"max(k)\" INTEGER = max(k)"),
        ]
    };
    let lines = |parts: Vec<Vec<String>>| parts.concat();
    let s = |lines: &[&str]| lines.iter().map(|l| l.to_string()).collect::<Vec<_>>();
    let cases: Vec<(&str, Vec<String>)> = vec![
        // A scalar subquery's value: a made read of `Value`.
        (
            "SELECT id FROM u WHERE k = (SELECT max(k) FROM w)",
            lines(vec![
                s(&[
                    "search u",
                    "  index u_k, made when the read opens: k = (subquery 0)",
                ]),
                max_k(2, 0),
                s(&["  columns: id", "output: id INTEGER = id"]),
            ]),
        ),
        // `Between` and `In` with a subquery's value; `Gives` beside one that waits.
        (
            "SELECT id FROM u WHERE k BETWEEN 1 AND (SELECT max(k) FROM w)",
            lines(vec![
                s(&[
                    "search u",
                    "  index u_k, made when the read opens: k BETWEEN 1 AND (subquery 0)",
                ]),
                max_k(2, 0),
                s(&["  columns: id", "output: id INTEGER = id"]),
            ]),
        ),
        (
            "SELECT id FROM u WHERE k IN (1, (SELECT max(k) FROM w))",
            lines(vec![
                s(&[
                    "search u",
                    "  index u_k, made when the read opens: k IN (1, (subquery 0))",
                ]),
                max_k(2, 0),
                s(&["  columns: id", "output: id INTEGER = id"]),
            ]),
        ),
        (
            "SELECT id FROM t WHERE a = 1 AND c > (SELECT max(k) FROM w)",
            lines(vec![
                s(&[
                    "search t",
                    "  index t_ac, made when the read opens: a = 1 AND c > (subquery 0)",
                ]),
                max_k(2, 0),
                s(&["  columns: id", "output: id INTEGER = id"]),
            ]),
        ),
        // A row bound beside a value that waits: written as its range would be, cut to
        // the index's columns (`t_ac` has no `id`), its conjunct left in the filter.
        (
            "SELECT id FROM t WHERE a = (SELECT max(k) FROM w) AND (c, id) > (2, 3)",
            lines(vec![
                s(&[
                    "search t",
                    "  index t_ac, made when the read opens: a = (subquery 0) AND c >= 2",
                ]),
                max_k(2, 0),
                s(&[
                    "  columns: id, c",
                    "  filter: (c, id) > (2, 3)",
                    "output: id INTEGER = id",
                ]),
            ]),
        ),
        (
            "SELECT id FROM t WHERE a = (SELECT max(k) FROM w) AND (c, a) <= (2, 3)",
            lines(vec![
                s(&[
                    "search t",
                    "  index t_ac, made when the read opens: a = (subquery 0) AND c <= 2",
                ]),
                max_k(2, 0),
                s(&[
                    "  columns: id, a, c",
                    "  filter: (c, a) <= (2, 3)",
                    "output: id INTEGER = id",
                ]),
            ]),
        ),
        // A set, kept in the filter too, and the filter's naming of it its number alone.
        (
            "SELECT id FROM u WHERE k IN (SELECT k FROM w WHERE id > 1)",
            s(&[
                "search u",
                "  index u_k, made when the read opens: k IN (subquery 0)",
                "    subquery 0, run at most once",
                "      search w",
                "        index w_pkey: id > 1",
                "        columns: k",
                "      output: k INTEGER = k",
                "  columns: id, k",
                "  filter: k IN (subquery 0)",
                "output: id INTEGER = id",
            ]),
        ),
        // A row set, and a quantified comparison.
        (
            "SELECT id FROM t WHERE (a, c) IN (SELECT id, k FROM w)",
            s(&[
                "search t",
                "  index t_ac, made when the read opens: (a, c) IN (subquery 0)",
                "    subquery 0, run at most once",
                "      scan w",
                "      output: id INTEGER = id, k INTEGER = k",
                "  columns: id, a, c",
                "  filter: (a, c) IN (subquery 0)",
                "output: id INTEGER = id",
            ]),
        ),
        (
            "SELECT id FROM u WHERE k > ALL (SELECT k FROM w)",
            s(&[
                "search u",
                "  index u_k, made when the read opens: k > ALL (subquery 0)",
                "    subquery 0, run at most once",
                "      scan w",
                "        columns: k",
                "      output: k INTEGER = k",
                "  columns: id",
                "output: id INTEGER = id",
            ]),
        ),
        // Correlated: a captured value in a made read and in a filter, one level out and
        // two; `EXISTS` with no output line.
        (
            "SELECT id FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.k = t.a \
                AND EXISTS (SELECT 1 FROM w WHERE w.k = t.c))",
            s(&[
                "scan t",
                "  columns: id, a, c",
                "  filter: EXISTS (subquery 1)",
                "    subquery 1, run for each row",
                "      search u",
                "        index u_k, made when the read opens: k = outer(a)",
                "        rows: none read",
                "        filter: EXISTS (subquery 0)",
                "          subquery 0, run for each row",
                "            scan w",
                "              columns: k",
                "              filter: k = outer(outer(c))",
                "output: id INTEGER = id",
            ]),
        ),
        (
            "SELECT t.id FROM t JOIN w ON w.id = t.id WHERE NOT EXISTS (SELECT 1 FROM u \
                WHERE u.v > t.r AND u.id IN (SELECT id FROM w AS w2 WHERE w2.k = t.a))",
            s(&[
                "join",
                "  scan t",
                "    columns: id, a, r",
                "    filter: NOT EXISTS (subquery 1)",
                "      subquery 1, run for each row",
                "        scan u",
                "          columns: id, v",
                "          filter: v > outer(t.r) AND id IN (subquery 0)",
                "            subquery 0, run for each row",
                "              scan w AS w2",
                "                filter: k = outer(outer(t.a))",
                "              output: id INTEGER = id",
                "  hold w",
                "    columns: id",
                "    keyed by: w.id = t.id",
                "    joining: w.id = t.id",
                "output: id INTEGER = t.id",
            ]),
        ),
        // An uncorrelated `EXISTS`.
        (
            "SELECT id FROM w WHERE EXISTS (SELECT 1 FROM u WHERE v > 2.0)",
            s(&[
                "scan w",
                "  columns: id",
                "  filter: EXISTS (subquery 0)",
                "    subquery 0, run at most once",
                "      scan u",
                "        columns: v",
                "        filter: v > 2.0",
                "output: id INTEGER = id",
            ]),
        ),
        // A captured alias, written as its expression.
        (
            "SELECT a + 1 AS y FROM t WHERE EXISTS (SELECT 1 FROM w WHERE w.k = y)",
            s(&[
                "scan t",
                "  columns: a",
                "  filter: EXISTS (subquery 0)",
                "    subquery 0, run for each row",
                "      scan w",
                "        columns: k",
                "        filter: k = outer(a + 1)",
                "output: y INTEGER = a + 1",
            ]),
        ),
        // Named again, a subquery is its number alone: an alias's value copied.
        (
            "SELECT (SELECT max(k) FROM w) AS m FROM u WHERE m > 0 ORDER BY m",
            lines(vec![
                s(&["sort (subquery 0)"]),
                max_k(1, 0),
                s(&[
                    "  scan u",
                    "    columns: none",
                    "    filter: (subquery 0) > 0",
                    "output: m INTEGER = (subquery 0)",
                ]),
            ]),
        ),
        // A row subquery's columns, written once, numbered from 1.
        (
            "SELECT id FROM u WHERE (k, id) = (SELECT k, id FROM w)",
            s(&[
                "scan u",
                "  columns: id, k",
                "  filter: k = (subquery 0).1 AND id = (subquery 0).2",
                "    subquery 0, run at most once",
                "      scan w",
                "      output: k INTEGER = k, id INTEGER = id",
                "output: id INTEGER = id",
            ]),
        ),
        // Each form of an expression, and a correlated scalar subquery as an item.
        (
            "SELECT id, (SELECT max(k) FROM w WHERE w.k < u.k) AS m FROM u \
                WHERE k NOT IN (SELECT k FROM w) AND v >= ANY (SELECT r FROM t) \
                AND (k, id) < ALL (SELECT k, id FROM w)",
            s(&[
                "scan u",
                "  columns: id, k, v",
                "  filter: k NOT IN (subquery 1) AND v >= ANY (subquery 2) \
                    AND (k, id) < ALL (subquery 3)",
                "    subquery 1, run at most once",
                "      scan w",
                "        columns: k",
                "      output: k INTEGER = k",
                "    subquery 2, run at most once",
                "      scan t",
                "        columns: r",
                "      output: r REAL = r",
                "    subquery 3, run at most once",
                "      scan w",
                "      output: k INTEGER = k, id INTEGER = id",
                "output: id INTEGER = id, m INTEGER = (subquery 0)",
                "  subquery 0, run for each row",
                "    group",
                "      aggregates: max(k)",
                "      shows: the row of max(k)",
                "      scan w",
                "        columns: k",
                "        filter: k < outer(k)",
                "    output: \"max(k)\" INTEGER = max(k)",
            ]),
        ),
        // A subquery in `FROM`, alone: merged into the block around it
        // (`docs/sql-from-merge-plan.md`), its table going by its alias.
        (
            "SELECT d.n FROM (SELECT n FROM u WHERE k = 1) AS d WHERE d.n > 'a'",
            s(&[
                "search u AS d",
                "  index u_k: k = 1",
                "  columns: n",
                "  filter: n COLLATE binary > 'a'",
                "output: n TEXT = n",
            ]),
        ),
        // One that stays, its `LIMIT` counting the rows before the condition around it,
        // which is not carried in.
        (
            "SELECT d.n FROM (SELECT n FROM u WHERE k = 1 LIMIT 5) AS d WHERE d.n > 'a'",
            s(&[
                "scan (subquery 0) AS d",
                "  subquery 0, in FROM, run once, its rows read as they are made",
                "    limit 5",
                "      search u",
                "        index u_k: k = 1",
                "        ids: sorted",
                "        columns: n",
                "    output: n TEXT = n",
                "  filter: n COLLATE binary > 'a'",
                "output: n TEXT = n",
            ]),
        ),
        // A compound as a subquery, its arms capturing as one.
        (
            "SELECT id FROM w WHERE EXISTS (SELECT 1 FROM t WHERE t.a = w.k \
                UNION ALL SELECT 2 FROM u WHERE u.k = w.id)",
            s(&[
                "scan w",
                "  filter: EXISTS (subquery 0)",
                "    subquery 0, run for each row",
                "      union all",
                "        arm 1",
                "          search t",
                "            index t_ac, made when the read opens: a = outer(k)",
                "            ids: sorted",
                "            rows: none read",
                "        arm 2",
                "          search u",
                "            index u_k, made when the read opens: k = outer(id)",
                "            ids: sorted",
                "            rows: none read",
                "output: id INTEGER = id",
            ]),
        ),
    ];
    for (text, lines) in cases {
        assert_eq!(text_of(&tx, text), lines.join("\n"), "\n{text}");
    }
}

/// The writes (section 4): each with its read and its tail, and an `INSERT`'s rows.
#[test]
fn writes() {
    let (_c, _magoi, db) = setup_tables("sql_explain_writes");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let rows: Vec<String> = (1..=10).map(|i| format!("({i}, {i})")).collect();
    let insert_ten = format!("INSERT INTO w VALUES {}", rows.join(", "));
    assert_texts(
        &tx,
        &[
            (
                "UPDATE u SET v = 0.0, n = n WHERE k = 3",
                &[
                    "update u",
                    "  set: v = 0.0, n = n",
                    "  search u",
                    "    index u_k: k = 3",
                    "    columns: n",
                ],
            ),
            (
                "UPDATE u SET k = k + 1 WHERE v > 1.0 ORDER BY k DESC LIMIT 1",
                &[
                    "update u",
                    "  set: k = k + 1",
                    "  limit 1",
                    "    sort k DESC",
                    "      search u",
                    "        index u_k: all",
                    "        ids: reverse index order",
                    "        columns: k, v",
                    "        filter: v > 1.0",
                ],
            ),
            (
                "DELETE FROM t WHERE b LIKE 'a%'",
                &[
                    "delete from t",
                    "  search t",
                    "    index t_b: b >= 'a' AND b < 'b'",
                    "    columns: b",
                    "    filter: b LIKE 'a%' COLLATE nocase",
                ],
            ),
            (
                "DELETE FROM w",
                &["delete from w", "  scan w", "    columns: none"],
            ),
            (
                "INSERT INTO u (id, n) VALUES (3, 'c')",
                &[
                    "insert into u",
                    "  values: 1 row",
                    "  row: 3, NULL, 'c', NULL",
                ],
            ),
            (
                &insert_ten,
                &[
                    "insert into w",
                    "  values: 10 rows",
                    "  row: 1, 1",
                    "  row: 2, 2",
                    "  row: 3, 3",
                    "  row: 4, 4",
                    "  row: 5, 5",
                    "  row: 6, 6",
                    "  row: 7, 7",
                    "  row: 8, 8",
                ],
            ),
            (
                "INSERT INTO u (n, id, v) SELECT b, id, 1.0 FROM t WHERE a = 2",
                &[
                    "insert into u",
                    "  columns: id = #2, k = NULL, n = #1, v = #3",
                    "  search t",
                    "    index t_ac: a = 2",
                    "    columns: id, b",
                    "  output: b TEXT = b, id INTEGER = id, \"1.0\" REAL = 1.0",
                ],
            ),
            (
                "INSERT INTO w VALUES ((SELECT max(k) FROM w) + 1, 0)",
                &[
                    "insert into w",
                    "  values: 1 row",
                    "  row: (subquery 0) + 1, 0",
                    "    subquery 0, run at most once",
                    "      group",
                    "        aggregates: max(k)",
                    "        shows: the row of max(k)",
                    "        scan w",
                    "          columns: k",
                    "      output: \"max(k)\" INTEGER = max(k)",
                ],
            ),
        ],
    );
}

/// The schema statements (assumption 25): a line for each thing each would make, every
/// name the stored one, and `nothing`; and `ALTER TABLE`'s.
#[test]
fn schema_statements() {
    let (_c, _magoi, db) = setup_tables("sql_explain_schema");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    assert_texts(
        &tx,
        &[
            (
                "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT COLLATE nocase, \
                    city TEXT NOT NULL, UNIQUE (name))",
                &[
                    "create table users",
                    "  column: id INTEGER NOT NULL",
                    "  column: name TEXT COLLATE nocase",
                    "  column: city TEXT NOT NULL",
                    "  index: users_pkey PRIMARY KEY (id)",
                    "  index: users_name_key UNIQUE (name)",
                ],
            ),
            (
                "CREATE TABLE \"a t\" (\"b c\" BLOB, d BOOLEAN, e REAL)",
                &[
                    "create table \"a t\"",
                    "  column: \"b c\" BLOB",
                    "  column: d BOOLEAN",
                    "  column: e REAL",
                ],
            ),
            (
                "CREATE INDEX u_kn ON u (k, n)",
                &["create index u_kn on u (k, n)"],
            ),
            (
                "CREATE UNIQUE INDEX u_n ON u (n)",
                &["create unique index u_n on u (n)"],
            ),
            ("DROP INDEX u_k", &["drop index u_k on u"]),
            ("DROP TABLE w", &["drop table w"]),
            ("CREATE TABLE IF NOT EXISTS w (a INTEGER)", &["nothing"]),
            ("DROP TABLE IF EXISTS nowhere", &["nothing"]),
            ("CREATE INDEX IF NOT EXISTS u_k ON u (n)", &["nothing"]),
            // `ALTER TABLE` (`docs/sql-alter-table-plan.md`, section 8): no `fill:` line
            // where the rows before the column read NULL.
            (
                "ALTER TABLE U ADD COLUMN z TEXT NOT NULL DEFAULT 'it''s'",
                &[
                    "alter table u",
                    "  add column: z TEXT NOT NULL",
                    "  fill: 'it''s'",
                ],
            ),
            (
                "ALTER TABLE t ADD f BOOLEAN DEFAULT (1 > 2)",
                &["alter table t", "  add column: f BOOLEAN", "  fill: FALSE"],
            ),
            (
                "ALTER TABLE \"my t\" ADD \"q r\" REAL",
                &["alter table \"my t\"", "  add column: \"q r\" REAL"],
            ),
            (
                "ALTER TABLE u ADD v2 INTEGER DEFAULT NULL",
                &["alter table u", "  add column: v2 INTEGER"],
            ),
            (
                "ALTER TABLE u DROP N",
                &["alter table u", "  drop column: n"],
            ),
        ],
    );
}

/// Expressions as SQL (section 5): parentheses where precedence needs them, a
/// comparison's collation always, a `BETWEEN`'s and an `IN`'s on the operand or on each
/// bound and element, a `LIKE`'s pattern written back, the literals, and names that need
/// quotes.
#[test]
fn expressions_and_literals() {
    let (_c, _magoi, db) = setup_tables("sql_explain_expressions");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let long = "x".repeat(70);
    let cut = format!("'{}'...", "x".repeat(64));
    let blob = "ab".repeat(70);
    let blob_cut = format!("x'{}'...", "ab".repeat(64));
    let items = [
        // Precedence.
        ("(a + 1) * 2", "(a + 1) * 2"),
        ("a + 1 > 5", "a + 1 > 5"),
        ("a - (c - 2)", "a - (c - 2)"),
        ("(a = 1) = (c = 2)", "a = 1 = (c = 2)"),
        ("TRUE = (TRUE = (c = 2))", "TRUE = (TRUE = (c = 2))"),
        ("a = 1 OR c = 2 AND a > c", "a = 1 OR c = 2 AND a > c"),
        ("(a = 1 OR c = 2) AND a > c", "(a = 1 OR c = 2) AND a > c"),
        ("NOT a = 1", "NOT a = 1"),
        ("(NOT a = 1) = (c = 2)", "(NOT a = 1) = (c = 2)"),
        ("-a", "-a"),
        ("- -a", "- -a"),
        ("-(a + c)", "-(a + c)"),
        ("a - -5", "a - -5"),
        ("a IS NULL = (c IS NOT NULL)", "a IS NULL = (c IS NOT NULL)"),
        ("(a > 1) IS NOT TRUE", "a > 1 IS NOT TRUE"),
        (
            "a BETWEEN c AND c + 1 = (c NOT BETWEEN 1 AND 2)",
            "a BETWEEN c AND c + 1 = (c NOT BETWEEN 1 AND 2)",
        ),
        ("CAST(a + 1 AS TEXT)", "CAST(a + 1 AS TEXT)"),
        // Collations.
        ("b = 'x'", "b COLLATE nocase = 'x'"),
        ("b COLLATE binary < 'x'", "b COLLATE binary < 'x'"),
        ("'x' >= b", "'x' COLLATE nocase >= b"),
        (
            "b BETWEEN 'a' AND 'c'",
            "b COLLATE nocase BETWEEN 'a' AND 'c'",
        ),
        (
            "b BETWEEN 'a' COLLATE binary AND 'c'",
            "b BETWEEN 'a' COLLATE binary AND 'c' COLLATE nocase",
        ),
        ("b IN ('a', 'c')", "b COLLATE nocase IN ('a', 'c')"),
        (
            "b IN ('a' COLLATE binary, 'c')",
            "b IN ('a' COLLATE binary, 'c' COLLATE nocase)",
        ),
        ("a IN (1, 2.5)", "a IN (1, 2.5)"),
        ("lower(b) = upper(b)", "lower(b) COLLATE binary = upper(b)"),
        ("nullif(b, 'a')", "nullif(b, 'a' COLLATE nocase)"),
        ("coalesce(a, c, 0)", "coalesce(a, c, 0)"),
        ("b LIKE 'a_%'", "b LIKE 'a_%' COLLATE nocase"),
        (
            r"b NOT LIKE 'a\_' ESCAPE '\'",
            r"b NOT LIKE 'a\_' COLLATE nocase ESCAPE '\'",
        ),
        (
            r"b LIKE '50!%' ESCAPE '!'",
            r"b LIKE '50\%' COLLATE nocase ESCAPE '\'",
        ),
        ("b LIKE b ESCAPE '!'", "b LIKE b COLLATE nocase ESCAPE '!'"),
        ("(a, c) < (1, 2)", "(a, c) < (1, 2)"),
        ("(b, a) = ('x', 1)", "b COLLATE nocase = 'x' AND a = 1"),
        (
            "(b, a) IN (('x', 1), ('y', 2))",
            "(b COLLATE nocase, a) IN (('x', 1), ('y', 2))",
        ),
        (
            "(b, a) BETWEEN ('x', 1) AND ('y' COLLATE binary, 2)",
            "(b, a) BETWEEN ('x' COLLATE nocase, 1) AND ('y' COLLATE binary, 2)",
        ),
        // Literals.
        ("1.0 + r", "1.0 + r"),
        ("r * 1e300", "r * 1e300"),
        ("r = -0.0", "r = -0.0"),
        ("r + 0.0 / 0.0", "r + -NaN"),
        ("r + 1e308 * 10.0", "r + inf"),
        ("r + -(1e308 * 10.0)", "r + -inf"),
        ("TRUE AND a > 1", "TRUE AND a > 1"),
        ("'it''s'", "'it''s'"),
        ("x'0AFF'", "x'0aff'"),
        ("x = x''", "x = x''"),
        ("-9223372036854775808 + a", "-9223372036854775808 + a"),
    ];
    for (item, want) in items {
        let text = format!("SELECT {item} AS e FROM t");
        let got = text_of(&tx, &text);
        let output = got
            .lines()
            .find_map(|line| line.strip_prefix("output: e "))
            .unwrap_or_else(|| panic!("{got}"));
        let (_, written) = output.split_once(" = ").unwrap();
        assert_eq!(written, want, "{text}");
    }
    // A long TEXT and a long BLOB are cut; a control character is escaped.
    let text = format!("SELECT '{long}' AS l, x'{blob}' AS m, 'a\tb\u{1b}' AS c FROM w");
    assert_eq!(
        text_of(&tx, &text),
        format!(
            "scan w\n  columns: none\noutput: l TEXT = {cut}, m BLOB = {blob_cut}, c TEXT = 'a\\u{{9}}b\\u{{1b}}'"
        )
    );
    // Names that need quotes, and one that does not.
    assert_texts(
        &tx,
        &[(
            "SELECT \"x\"\"y\", \"Z\", \"a b\" + 1 AS \"the sum\" FROM \"my t\" AS \"q 1\" \
                WHERE \"a b\" = 1",
            &[
                "search \"my t\" AS \"q 1\"",
                "  index \"my index\": \"a b\" = 1",
                "output: \"x\"\"y\" TEXT = \"x\"\"y\", Z INTEGER = Z, \
                    \"the sum\" INTEGER = \"a b\" + 1",
            ],
        )],
    );
}

/// A name, or an item's text that names its column, holding a line break or another
/// control character is written with it escaped, as a TEXT literal's is, so that no line
/// holds a line break (found by the review): through `Display` and through `execute`.
#[test]
fn names_hold_no_line_break() {
    let (_c, _magoi, db) = setup_tables("sql_explain_names_breaks");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    assert_texts(
        &tx,
        &[
            (
                "SELECT a +\n 1 FROM t",
                &[
                    "scan t",
                    "  columns: a",
                    "output: \"a +\\u{a} 1\" INTEGER = a + 1",
                ],
            ),
            (
                "SELECT x.a AS \"x\ny\" FROM t AS \"x\" WHERE \"x\".a = 1",
                &[
                    "search t AS x",
                    "  index t_ac: a = 1",
                    "  rows: a from the index",
                    "output: \"x\\u{a}y\" INTEGER = a",
                ],
            ),
            (
                "SELECT DISTINCT b AS \"x\ny\" FROM t",
                &[
                    "distinct by \"x\\u{a}y\" COLLATE nocase",
                    "  scan t",
                    "    columns: b",
                    "output: \"x\\u{a}y\" TEXT = b",
                ],
            ),
            (
                "CREATE TABLE \"n\ne\" (\"c\tl\" INTEGER PRIMARY KEY)",
                &[
                    "create table \"n\\u{a}e\"",
                    "  column: \"c\\u{9}l\" INTEGER NOT NULL",
                    "  index: \"n\\u{a}e_pkey\" PRIMARY KEY (\"c\\u{9}l\")",
                ],
            ),
        ],
    );
    let rows = explained(
        &mut tx,
        "SELECT a +\n 1, a AS \"\u{1b}\" FROM t AS \"x\ny\"",
    );
    assert_eq!(
        rows,
        [
            "scan t AS \"x\\u{a}y\"",
            "  columns: a",
            "output: \"a +\\u{a} 1\" INTEGER = a + 1, \"\\u{1b}\" INTEGER = a",
        ]
    );
}

/// An alias of the query around a subquery, captured, whose value names an alias
/// captured from further out (found by the review): written as its expression, and inside
/// it an alias already written there `outer(...)`, so that the text grows with the
/// statement and not as the namings multiplied through the levels.
#[test]
fn an_alias_captured_through_levels() {
    let (_c, _magoi, db) = setup_tables("sql_explain_alias_levels");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // `n` namings of the alias around at each of `levels` levels of subqueries.
    let statement = |n: usize, levels: usize| {
        let mut text = String::from("SELECT a AS m0 FROM t WHERE EXISTS (");
        for level in 1..=levels {
            let sum = vec![format!("m{}", level - 1); n].join(" + ");
            text += &format!("SELECT {sum} AS m{level} FROM w WHERE EXISTS (");
        }
        text += &format!("SELECT 1 FROM w WHERE k = m{levels}");
        text + &")".repeat(levels + 1)
    };
    assert_texts(
        &tx,
        &[(
            &statement(3, 2),
            &[
                "scan t",
                "  columns: a",
                "  filter: EXISTS (subquery 2)",
                "    subquery 2, run for each row",
                "      scan w",
                "        columns: none",
                "        filter: EXISTS (subquery 1)",
                "          subquery 1, run for each row",
                "            scan w",
                "              columns: none",
                "              filter: EXISTS (subquery 0)",
                "                subquery 0, run for each row",
                "                  scan w",
                "                    columns: k",
                "                    filter: k = outer(outer(outer(a) + outer(...) + outer(...)) \
                    + outer(...) + outer(...))",
                "output: m0 INTEGER = a",
            ],
        )],
    );
    // Ten namings a level, twelve levels: a text of the statement's order.
    let text = statement(10, 12);
    let written = text_of(&tx, &text);
    assert!(
        written.len() < 5 * text.len(),
        "{} for {}",
        written.len(),
        text.len()
    );
}

/// The new reads' lines (`docs/sql-new-reads-plan.md`, sections 8 to 14 and 18), each read
/// forced (the margin off) but where it is weighed on `h`, 2,000 rows not analysed, as chosen:
/// a count from an index's length and from its ranges; the first and the last of a range; an end
/// with a filter left and its budget; a quantified comparison's edges; a grouping by hops, and
/// on trial with its budget; any of and all of several indexes; a read past a first column, and
/// on trial with its budget; a lookup batched and one kept; and in an `EXPLAIN ESTIMATE` a table
/// held and keyed and a lookup kept, looked up for its values.
#[test]
fn the_new_reads_lines() {
    use crate::sql::plan::{LoopOrder, NewReads};
    let (_c, _magoi, db) = setup_tables("sql_explain_new_reads");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    run(
        &mut tx,
        "CREATE TABLE h (id INTEGER PRIMARY KEY, g INTEGER, s INTEGER)",
    )
    .unwrap();
    run(&mut tx, "CREATE INDEX h_gs ON h (g, s)").unwrap();
    let rows: Vec<String> = (1..=2_000)
        .map(|i| format!("({i}, {}, {})", i % 5, i % 7))
        .collect();
    run(
        &mut tx,
        &format!("INSERT INTO h VALUES {}", rows.join(", ")),
    )
    .unwrap();
    let forced = Choices {
        new_reads: Some(NewReads {
            margin: false,
            ..NewReads::ALL
        }),
        ..Choices::default()
    };
    let looked_up = |kept: bool| Choices {
        order: LoopOrder::Written,
        reads: Reads::Lookups,
        new_reads: Some(NewReads {
            margin: false,
            kept,
            ..NewReads::ALL
        }),
        ..Choices::default()
    };
    let chosen = Choices::default();
    let cases: [(&str, &Choices, &[&str]); 12] = [
        (
            "SELECT count(*) FROM t",
            &forced,
            &[
                "group",
                "  aggregates: count(*)",
                "  count(*) from: the length of index t_pkey",
                "output: \"count(*)\" INTEGER = count(*)",
            ],
        ),
        (
            "SELECT count(a), min(a), max(a) FROM t WHERE a > 0",
            &forced,
            &[
                "group",
                "  aggregates: count(a), min(a), max(a)",
                "  count(a) from: index t_ac: a > 0",
                "  min(a) from: the first of index t_ac: a > 0",
                "  max(a) from: the last of index t_ac: a > 0",
                "output: \"count(a)\" INTEGER = count(a), \"min(a)\" INTEGER = min(a), \
                 \"max(a)\" INTEGER = max(a)",
            ],
        ),
        (
            "SELECT max(a) FROM t WHERE r > 1.0",
            &forced,
            &[
                "group",
                "  aggregates: max(a)",
                "  shows: the row of max(a)",
                "  max(a) from: the last of index t_ac: all",
                "    gives up after: 8 rows, then: the rows read and grouped",
                "  filter: r > 1.0",
                "output: \"max(a)\" INTEGER = max(a)",
            ],
        ),
        (
            "SELECT id FROM u WHERE k > ALL (SELECT a FROM t)",
            &forced,
            &[
                "search u",
                "  index u_k, made when the read opens: k > ALL (subquery 0)",
                "    subquery 0, its edges from: index t_ac: all",
                "  columns: id",
                "output: id INTEGER = id",
            ],
        ),
        (
            "SELECT a, count(*), max(c) FROM t GROUP BY a",
            &forced,
            &[
                "group by a, by hops of index t_ac",
                "  aggregates: count(*), max(c)",
                "  shows: the row of max(c)",
                "  scan t",
                "    columns: a, c",
                "output: a INTEGER = a, \"count(*)\" INTEGER = count(*), \"max(c)\" INTEGER = \
                 max(c)",
            ],
        ),
        (
            "SELECT g, count(*) FROM h GROUP BY g",
            &chosen,
            &[
                "group by g, by hops of index h_gs",
                "  gives up after: 3 groups, then: its rows",
                "  aggregates: count(*)",
                "  scan h",
                "    columns: g",
                "output: g INTEGER = g, \"count(*)\" INTEGER = count(*)",
            ],
        ),
        (
            "SELECT id FROM t WHERE a = 1 OR b = 'x'",
            &forced,
            &[
                "search t",
                "  any of:",
                "    index t_ac: a = 1",
                "    index t_b: b = 'x'",
                "  ids: sorted",
                "  columns: id, a, b",
                "  filter: a = 1 OR b COLLATE nocase = 'x'",
                "output: id INTEGER = id",
            ],
        ),
        (
            "SELECT id FROM t WHERE a > 0 AND b > 'a'",
            &forced,
            &[
                "search t",
                "  all of:",
                "    index t_b: b > 'a'",
                "    index t_ac: a > 0",
                "  ids: sorted",
                "  columns: id",
                "output: id INTEGER = id",
            ],
        ),
        (
            "SELECT id FROM h WHERE s = 3",
            &chosen,
            &[
                "search h",
                "  index h_gs, past g: s = 3",
                "  ids: sorted",
                "  columns: id, s",
                "  filter: s = 3",
                "  gives up after: 3 values of g, then: a scan",
                "output: id INTEGER = id",
            ],
        ),
        (
            "SELECT t.id, u.n FROM t JOIN u ON u.k = t.a",
            &looked_up(false),
            &[
                "join",
                "  scan t",
                "    columns: id, a",
                "  lookup u",
                "    index u_k, for each outer row: k = t.a",
                "    batched",
                "    columns: n",
                "output: id INTEGER = t.id, n TEXT = u.n",
            ],
        ),
        (
            "SELECT t.id, u.n FROM t JOIN u ON u.k = t.a",
            &looked_up(true),
            &[
                "join",
                "  scan t",
                "    columns: id, a",
                "  lookup u",
                "    index u_k, for each outer row: k = t.a",
                "    kept by: t.a",
                "    columns: n",
                "output: id INTEGER = t.id, n TEXT = u.n",
            ],
        ),
        (
            "SELECT t.id, w.id FROM t JOIN w ON w.k = t.a",
            &forced,
            &[
                "join",
                "  scan t",
                "    columns: id, a",
                "  hold w",
                "    keyed by: w.k = t.a",
                "    joining: w.k = t.a",
                "output: id INTEGER = t.id, id INTEGER = w.id",
            ],
        ),
    ];
    for (text, choices, lines) in cases {
        let plan = super::support::plan_with(&tx, text, choices);
        check_text(&plan);
        let got = crate::sql::explain::lines(&plan.0, false);
        assert_eq!(got.join("\n"), lines.join("\n"), "\n{text}");
    }
    // The estimate's words: a table held and keyed, and a lookup kept, looked up for its values.
    for (text, words) in [
        (
            "SELECT t.id, w.id FROM t JOIN w ON w.k = t.a",
            "1 rows held and keyed (guessed)",
        ),
        (
            "SELECT t.id, h.s FROM t JOIN h ON h.g = t.a",
            "looked up for 1 values",
        ),
    ] {
        let text = format!("EXPLAIN ESTIMATE {text}");
        let plan = super::support::plan_with(&tx, &text, &forced);
        check_text(&plan);
        let lines = crate::sql::explain::lines(&plan.0, true);
        assert!(
            (lines.iter()).any(|l| l.trim_start().starts_with("estimate: ") && l.contains(words)),
            "{text}: {lines:#?}"
        );
    }
}
