//! Names in a subquery (`docs/sql-subqueries-plan.md`, section 5), line by line: the
//! subquery's own column first, its alias hiding an outer table, its select item's alias
//! before an outer column in each part; an outer alias found where a name in the
//! subquery's place would find one, after the outer query's column, its value taken once
//! a run and failing the run; an outer alias of an aggregate; an outer aggregate written
//! out not found; `Ambiguous` not passed outwards; a qualifier two queries out; an `ON`'s
//! subquery seeing what the `ON` sees; a name in an `ON` of a later table not looked for
//! outside.

use super::joins::rows_of;
use super::subqueries::assert_evaluation;
use super::support::{Sim, assert_invalid, assert_name, at, first, query, run, setup_tables};
use crate::model::tables::{Tx, Value};
use crate::sql::{NameError, Span};

/// The tables of section 21's check against SQLite: `a (id, x, name)` of 3 rows,
/// `b (id, a_id, y, name COLLATE nocase)` of 4 with a NULL `a_id`, `c (id, z)`, and
/// `e (id, v)` empty.
pub(super) fn setup(tx: &mut Tx<Sim>) {
    for text in [
        "CREATE TABLE a (id INTEGER PRIMARY KEY, x INTEGER, name TEXT)",
        "CREATE TABLE b (id INTEGER PRIMARY KEY, a_id INTEGER, y INTEGER, name TEXT COLLATE nocase)",
        "CREATE TABLE c (id INTEGER PRIMARY KEY, z INTEGER)",
        "CREATE TABLE e (id INTEGER PRIMARY KEY, v INTEGER)",
        "INSERT INTO a VALUES (1, 10, 'ann'), (2, 20, 'bob'), (3, 30, 'cy')",
        "INSERT INTO b VALUES (1, 1, 100, 'ANN'), (2, 1, 200, 'x'), (3, 2, 300, 'Bob'), (4, NULL, 400, NULL)",
        "INSERT INTO c VALUES (1, 7), (2, 8)",
    ] {
        run(tx, text).unwrap();
    }
}

fn the_name(text: &str, name: &str) -> Span {
    first(text, name)
}

/// The first `n` bytes of `span`.
fn cut(span: Span, n: usize) -> Span {
    Span::new(span.start, span.start + n)
}

#[test]
fn the_subquerys_own_names_first() {
    let (_c, _magoi, db) = setup_tables("sql_sub_names_own");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // A bare name is the subquery's own column first: `b.id`, not `a.id`.
    let text =
        "SELECT id, (SELECT id FROM b WHERE b.a_id = a.id ORDER BY id LIMIT 1) FROM a ORDER BY id";
    assert_eq!(
        query(&mut tx, text),
        [
            vec![Value::Integer(1), Value::Integer(1)],
            vec![Value::Integer(2), Value::Integer(3)],
            vec![Value::Integer(3), Value::Null],
        ]
    );
    // Its alias hides an outer table of that name.
    let text = "SELECT (SELECT a.y FROM b AS a WHERE a.id = 2) FROM a WHERE id = 1";
    assert_eq!(query(&mut tx, text), rows_of(&[&[200]]));
    let text = "SELECT (SELECT a.x FROM b AS a WHERE a.id = 2) FROM a WHERE id = 1";
    assert_name(
        run(&mut tx, text),
        NameError::NoColumn,
        "x",
        cut(at(text, "x FROM b"), 1),
    );
    // Its select item's alias before an outer column, in its `WHERE` and its `ON`, a
    // key, a `HAVING` and a sort key: `x` is `b.y`, not `a.x`.
    for (sub, want) in [
        (
            "(SELECT b.y AS x FROM b WHERE x > 150 ORDER BY x LIMIT 1)",
            200,
        ),
        (
            "(SELECT b.y AS x FROM b JOIN c ON x > 150 AND c.id = 1 ORDER BY x LIMIT 1)",
            200,
        ),
        ("(SELECT b.y AS x FROM b GROUP BY x HAVING x > 350)", 400),
        ("(SELECT b.y AS x FROM b ORDER BY x DESC LIMIT 1)", 400),
        ("(SELECT b.y AS x FROM b ORDER BY x + 0 DESC LIMIT 1)", 400),
    ] {
        let text = format!("SELECT {sub} FROM a ORDER BY id");
        assert_eq!(
            query(&mut tx, &text),
            rows_of(&[&[want], &[want], &[want]]),
            "{text}"
        );
    }
}

#[test]
fn an_outer_alias() {
    let (_c, _magoi, db) = setup_tables("sql_sub_names_outer_alias");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // Found from a subquery in the `WHERE`, an expression of it included.
    let all = rows_of(&[&[1], &[2]]);
    for text in [
        "SELECT id AS k FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.a_id = k) ORDER BY k",
        "SELECT id + 0 AS k FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.a_id = k) ORDER BY k",
    ] {
        assert_eq!(query(&mut tx, text), all, "{text}");
    }
    // From an `ON`, a key, a `HAVING` and a sort key.
    let text = "SELECT a.id AS k, c.id FROM a JOIN c ON EXISTS (SELECT 1 FROM b WHERE b.a_id = k AND b.y = c.id * 100) ORDER BY k";
    assert_eq!(query(&mut tx, text), rows_of(&[&[1, 1], &[1, 2]]));
    let text =
        "SELECT a_id AS k, count(*) FROM b GROUP BY (SELECT x FROM a WHERE a.id = k) ORDER BY k";
    assert_eq!(query(&mut tx, text).len(), 3);
    let text = "SELECT id AS k FROM a GROUP BY id HAVING EXISTS (SELECT 1 FROM b WHERE b.a_id = k) ORDER BY k";
    assert_eq!(query(&mut tx, text), all);
    let text = "SELECT id AS k FROM a ORDER BY (SELECT count(*) FROM b WHERE b.a_id = k), id";
    assert_eq!(query(&mut tx, text), rows_of(&[&[3], &[2], &[1]]));
    // Not from a select item: an item does not see another's alias.
    let text = "SELECT id AS k, (SELECT count(*) FROM b WHERE b.a_id = k) FROM a";
    assert_name(
        run(&mut tx, text),
        NameError::NoColumn,
        "k",
        cut(at(text, "k)"), 1),
    );
    // A column of the outer query first: `a.x`, not the alias `x`.
    let text =
        "SELECT id AS x FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.y = x * 10) ORDER BY id";
    assert_eq!(query(&mut tx, text), rows_of(&[&[1], &[2], &[3]]));
    // An alias the subquery's own table has as a column names the column.
    let text = "SELECT id AS y FROM a WHERE EXISTS (SELECT 1 FROM b WHERE y = 100) ORDER BY id";
    assert_eq!(query(&mut tx, text), rows_of(&[&[1], &[2], &[3]]));
    // Its value is taken when the run starts, whether or not the run reads it: an
    // alias that fails fails the run, over an empty table too.
    let text = "SELECT x / 0 AS k FROM a WHERE EXISTS (SELECT 1 FROM e WHERE e.v = k)";
    assert_evaluation(run(&mut tx, text), "division by zero", at(text, "x / 0"));
    // Named twice, one capture.
    let text =
        "SELECT id AS k FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.a_id = k AND b.id >= k)";
    let plan = format!(
        "{:?}",
        super::support::plan_with(&tx, text, &Default::default())
    );
    assert_eq!(plan.matches("Alias(").count(), 1, "{plan}");
}

#[test]
fn an_outer_alias_of_an_aggregate() {
    let (_c, _magoi, db) = setup_tables("sql_sub_names_aggregate");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // Found where the part may bind an aggregate: the `HAVING` of an aggregate query.
    let text = "SELECT a_id, count(*) AS n FROM b GROUP BY a_id HAVING EXISTS (SELECT 1 FROM a WHERE a.id = n) ORDER BY a_id";
    assert_eq!(
        query(&mut tx, text),
        [
            vec![Value::Null, Value::Integer(1)],
            vec![Value::Integer(1), Value::Integer(2)],
            vec![Value::Integer(2), Value::Integer(1)],
        ]
    );
    // Refused where none may stand, with the part's own text.
    let text = "SELECT count(*) AS n FROM b WHERE EXISTS (SELECT 1 FROM a WHERE a.id = n)";
    let n = at(text, "n)");
    assert_invalid(
        run(&mut tx, text),
        "an aggregate function in `WHERE`",
        Span::new(n.start, n.start + 1),
    );
    // An outer aggregate written out is the subquery's own, in its own `WHERE`.
    let text =
        "SELECT a_id FROM b GROUP BY a_id HAVING 2 = (SELECT count(*) FROM b WHERE b.y > count(*))";
    assert_invalid(
        run(&mut tx, text),
        "an aggregate function in `WHERE`",
        cut(at(text, "count(*))"), 8),
    );
}

#[test]
fn ambiguous_qualifiers_and_what_an_on_sees() {
    let (_c, _magoi, db) = setup_tables("sql_sub_names_ambiguous");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // `Ambiguous` in the subquery is not passed outwards.
    let text = "SELECT (SELECT max(id) FROM b, c) FROM a";
    assert_name(
        run(&mut tx, text),
        NameError::Ambiguous,
        "id",
        cut(at(text, "id) FROM b"), 2),
    );
    // A qualifier found two queries out.
    let text = "SELECT id, (SELECT (SELECT a.x + c.z FROM c WHERE c.id = 1) FROM b WHERE b.id = 1) FROM a ORDER BY id";
    assert_eq!(
        query(&mut tx, text),
        rows_of(&[&[1, 17], &[2, 27], &[3, 37]])
    );
    // A qualifier no query has.
    let text = "SELECT (SELECT nope.x FROM b WHERE b.id = 1) FROM a";
    assert_name(
        run(&mut tx, text),
        NameError::NoTable,
        "nope",
        the_name(text, "nope"),
    );
    // `t.c` where the subquery has `t` and no `c` is `NoColumn`, though an outer `t` has.
    let text = "SELECT (SELECT a.x FROM b a WHERE a.id = 1) FROM a";
    assert_name(
        run(&mut tx, text),
        NameError::NoColumn,
        "x",
        cut(at(text, "x FROM b"), 1),
    );
    // An `ON`'s subquery sees the tables up to its join's, and no later one.
    let text =
        "SELECT a.id FROM a JOIN b ON EXISTS (SELECT 1 FROM e WHERE e.v = c.id) JOIN c ON TRUE";
    assert_name(
        run(&mut tx, text),
        NameError::NoTable,
        "c",
        at(text, "c.id").start_of_name(),
    );
    let text = "SELECT a.id, b.id FROM a JOIN b ON EXISTS (SELECT 1 FROM c WHERE c.id = b.a_id AND a.id = 1) ORDER BY b.id";
    assert_eq!(query(&mut tx, text), rows_of(&[&[1, 1], &[1, 2], &[1, 3]]));
    // And an `ON` inside a subquery sees what an `ON` sees, and a name of a table of the
    // subquery's `FROM` written after it is the error it is at the top, not looked for
    // outside (the user's decision of 26 November 2026, after the review of the plan):
    // bare, `NoColumn`, though the outer `a` has an `x` (SQLite 3.50.4 takes the later
    // `d.x`, and gives 6 for each row).
    let inner = "SELECT count(*) FROM c JOIN b ON b.a_id = x / 10 JOIN a d ON d.id = b.a_id";
    assert_name(
        run(&mut tx, inner),
        NameError::NoColumn,
        "x",
        at(inner, "x"),
    );
    let text = format!("SELECT a.id, ({inner}) FROM a ORDER BY a.id");
    assert_name(
        run(&mut tx, &text),
        NameError::NoColumn,
        "x",
        cut(at(&text, "x / 10"), 1),
    );
    // Qualified, `NoTable`, whether or not a query around goes by `d`.
    for text in [
        "SELECT a.id, (SELECT count(*) FROM c JOIN b ON b.a_id = d.x / 10 JOIN a d ON d.id = b.a_id) FROM a",
        "SELECT d.id, (SELECT count(*) FROM c JOIN b ON b.a_id = d.x / 10 JOIN a d ON d.id = b.a_id) FROM a d",
    ] {
        assert_name(
            run(&mut tx, text),
            NameError::NoTable,
            "d",
            at(text, "d.x").start_of_name(),
        );
    }
    // The same from a subquery in that `ON`: its `d.x` is not the outer `d`'s either.
    let text = "SELECT d.id, (SELECT count(*) FROM c JOIN b ON EXISTS (SELECT 1 FROM e WHERE e.v = d.x) JOIN a d ON TRUE) FROM a d";
    assert_name(
        run(&mut tx, text),
        NameError::NoTable,
        "d",
        at(text, "d.x").start_of_name(),
    );
    // A name no table of the subquery's `FROM` has is still looked for outside: the
    // later `e` has no `x`, so `x` is the outer `a.x`.
    let text = "SELECT a.id, (SELECT count(*) FROM c JOIN b ON b.a_id = x / 10 LEFT JOIN e ON TRUE) FROM a ORDER BY a.id";
    assert_eq!(query(&mut tx, text), rows_of(&[&[1, 4], &[2, 2], &[3, 0]]));
    // Written in the later table's `ON`, it gives SQLite's.
    let text = "SELECT a.id, (SELECT count(*) FROM c JOIN b ON TRUE JOIN a d ON d.id = b.a_id AND b.a_id = d.x / 10) FROM a ORDER BY a.id";
    assert_eq!(query(&mut tx, text), rows_of(&[&[1, 6], &[2, 6], &[3, 6]]));
}

/// The span of the qualifier at the start of a `t.c`.
trait StartOfName {
    fn start_of_name(self) -> Span;
}

impl StartOfName for Span {
    fn start_of_name(self) -> Span {
        Span::new(self.start, self.start + 1)
    }
}
