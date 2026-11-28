//! A subquery in `FROM` (`docs/sql-subqueries-plan.md`, section 10): its columns' names,
//! types and collations; two columns of one name; an untyped column refused; nothing
//! outside it seen; run once, and not when no row reaches it (by `exec::note::runs`, this
//! plan's way); its order kept by a one-table query; joined each way, held and past the
//! budget; grouped, `DISTINCT` and with a tail; nested 16 deep; as an `INSERT`'s source;
//! and inside a subquery of an expression.

use super::joins::{given, rows_of, sorted};
use super::sub_names::setup;
use super::support::{
    Sim, assert_invalid, assert_name, at, first, plan_with, query, query_with, rows_with, run,
    setup_tables,
};
use crate::model::tables::{Tx, Type, Value};
use crate::sql::exec::{HOLD_BYTES, WALK_FACTOR, note};
use crate::sql::plan::{Access, Choices, Node, Reads, Rewrites, Source};
use crate::sql::{self, NameError, Params, Span};

fn int(i: i64) -> Value {
    Value::Integer(i)
}

/// Stages 1 and 3 alone: a subquery in `FROM` stays a source of its own, made once and
/// scanned, as these tests are about (`docs/sql-from-merge-plan.md`, section 15).
fn unmerged() -> Choices {
    Choices {
        rewrites: Rewrites::Proofs,
        ..Choices::default()
    }
}

#[test]
fn its_columns() {
    let (_c, _magoi, db) = setup_tables("sql_derived_columns");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // Named as its result columns are: a column's stored name, an alias, an item's text.
    let text = "SELECT * FROM (SELECT id, x AS w, x + 1, name FROM a) t WHERE t.id = 1";
    let result = run(&mut tx, text).unwrap();
    assert_eq!(result.columns(), ["id", "w", "x + 1", "name"]);
    assert_eq!(
        result.types(),
        [
            Some(Type::Integer),
            Some(Type::Integer),
            Some(Type::Integer),
            Some(Type::Text)
        ]
    );
    assert_eq!(
        result.rows(),
        [[int(1), int(10), int(11), Value::text("ann")]]
    );
    // An expression's column is named by its text, quoted.
    let text = r#"SELECT t."x + 1" FROM (SELECT x + 1 FROM a) t ORDER BY 1 + t."x + 1""#;
    assert_eq!(query(&mut tx, text), rows_of(&[&[11], &[21], &[31]]));
    // Two columns of one name: `*` gives both, and naming one is `Ambiguous`.
    let text = "SELECT * FROM (SELECT id, id FROM a) t WHERE t.id + 0 > 0";
    assert_name(
        run(&mut tx, text),
        NameError::Ambiguous,
        "id",
        at(text, "id + 0").cut(2),
    );
    let text = "SELECT * FROM (SELECT id, id FROM a WHERE id = 2) t";
    assert_eq!(query(&mut tx, text), rows_of(&[&[2, 2]]));
    let text = "SELECT id FROM (SELECT id, id FROM a) t";
    assert_name(
        run(&mut tx, text),
        NameError::Ambiguous,
        "id",
        first(text, "id"),
    );
    // An untyped NULL column, at its select item.
    let text = "SELECT * FROM (SELECT id, NULL FROM a) t";
    assert_invalid(
        run(&mut tx, text),
        "a column of no type in a subquery in FROM: write a CAST",
        at(text, "NULL"),
    );
    let text = "SELECT * FROM (SELECT id, CAST(NULL AS TEXT) AS n FROM a WHERE id = 1) t";
    assert_eq!(query(&mut tx, text), [[int(1), Value::Null]]);
}

#[test]
fn its_collations() {
    let (_c, _magoi, db) = setup_tables("sql_derived_collations");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // A column keeps its item's collation: `b.name` is `nocase`.
    let text = "SELECT t.id FROM (SELECT id, name FROM b) t WHERE t.name = 'ann'";
    assert_eq!(query(&mut tx, text), rows_of(&[&[1]]));
    let text =
        "SELECT t.id FROM (SELECT id, name COLLATE binary AS name FROM b) t WHERE t.name = 'ann'";
    assert!(query(&mut tx, text).is_empty());
    // An item with no collation gives a column with none, which compares as the other
    // operand says, or as `binary`.
    let text = "SELECT t.id FROM (SELECT id, lower(name) AS n FROM b) t WHERE t.n = 'ANN'";
    assert!(query(&mut tx, text).is_empty());
    let text = "SELECT t.id FROM (SELECT id, lower(name) AS n FROM b) t, b WHERE t.n = b.name AND b.id = 1";
    assert_eq!(query(&mut tx, text), rows_of(&[&[1]]));
    // Two columns of different collations compared are refused, as in a join.
    let text = "SELECT * FROM (SELECT name FROM b) t, a WHERE t.name = a.name";
    assert_invalid(
        run(&mut tx, text),
        "two columns of different collations compared: write `COLLATE`",
        at(text, "t.name = a.name"),
    );
    // An `IN` and a sort key by the column's collation.
    let text =
        "SELECT t.id FROM (SELECT id, name FROM b) t WHERE t.name IN ('ann', 'BOB') ORDER BY t.id";
    assert_eq!(query(&mut tx, text), rows_of(&[&[1], &[3]]));
    let text = "SELECT t.name FROM (SELECT name FROM b WHERE name IS NOT NULL) t ORDER BY t.name";
    assert_eq!(
        query(&mut tx, text),
        [
            [Value::text("ANN")],
            [Value::text("Bob")],
            [Value::text("x")]
        ]
    );
}

#[test]
fn nothing_outside_it_is_seen() {
    let (_c, _magoi, db) = setup_tables("sql_derived_outside");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // Not the table beside it.
    let text = "SELECT * FROM a, (SELECT y FROM b WHERE b.a_id = a.id) t";
    assert_name(
        run(&mut tx, text),
        NameError::NoTable,
        "a",
        at(text, "a.id").cut(1),
    );
    // Nor the query around a subquery it stands in.
    let text = "SELECT (SELECT count(*) FROM (SELECT * FROM b WHERE b.a_id = a.id) t) FROM a";
    assert_name(
        run(&mut tx, text),
        NameError::NoTable,
        "a",
        at(text, "a.id").cut(1),
    );
    let text = "SELECT (SELECT count(*) FROM (SELECT * FROM b WHERE a_id = x) t) FROM a";
    assert_name(
        run(&mut tx, text),
        NameError::NoColumn,
        "x",
        at(text, "x)").cut(1),
    );
}

#[test]
fn run_once_and_not_when_no_row_reaches_it() {
    // How often it is run is this plan's way: planned without the merges, which take such
    // a subquery into the query around it (`docs/sql-from-merge-plan.md`) and run nothing.
    let (_c, _magoi, db) = setup_tables("sql_derived_runs");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let unmerged_rows = |tx: &mut Tx<Sim>, text: &str| {
        rows_with(tx, text, &unmerged(), WALK_FACTOR, HOLD_BYTES).unwrap()
    };
    let runs = |tx: &mut Tx<Sim>, text: &str| {
        note::runs();
        let rows = unmerged_rows(tx, text);
        (note::runs(), rows.len())
    };
    // Once, however often a join reads it, held or read again past the budget.
    let text = "SELECT a.id, t.y FROM a, (SELECT y FROM b) t";
    assert_eq!(runs(&mut tx, text), (1, 12));
    for budget in [0, u64::MAX] {
        for order in [[0, 1], [1, 0]] {
            note::runs();
            let rows = rows_with(&mut tx, text, &given(&order, Reads::Held), 16, budget).unwrap();
            assert_eq!((note::runs(), rows.len()), (1, 12), "{order:?} at {budget}");
        }
    }
    // Not at all when no row reaches it: the first table gives none.
    let text = "SELECT * FROM e CROSS JOIN (SELECT y FROM b) t";
    assert_eq!(runs(&mut tx, text), (0, 0));
    // A subquery of it that fails is not run either.
    let text = "SELECT * FROM e CROSS JOIN (SELECT (SELECT y FROM b) FROM b) t";
    assert_eq!(runs(&mut tx, text), (0, 0));
    // It reads all of its table, the `WHERE` around it not carried inside.
    let text = "SELECT * FROM (SELECT * FROM b) t WHERE t.id = 1";
    note::take();
    assert_eq!(unmerged_rows(&mut tx, text).len(), 1);
    assert_eq!(note::take(), (0, 4));
    // Merged, it is read through the index, one row, and runs nothing.
    note::take();
    note::runs();
    assert_eq!(query(&mut tx, text).len(), 1);
    let ((by_id, walked), runs) = (note::take(), note::runs());
    assert_eq!((by_id + walked, runs), (1, 0));
}

#[test]
fn its_order_and_its_reads() {
    let (_c, _magoi, db) = setup_tables("sql_derived_order");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // A one-table query with no tail keeps its rows' order.
    let text = "SELECT t.y FROM (SELECT y FROM b ORDER BY y DESC) t";
    assert_eq!(
        query(&mut tx, text),
        rows_of(&[&[400], &[300], &[200], &[100]])
    );
    // It is scanned: no index is picked (without the merges; merged, it is `b`).
    let text = "SELECT * FROM (SELECT * FROM b) t WHERE t.id = 1";
    let plan = plan_with(&tx, text, &unmerged());
    match plan.0 {
        Node::Query {
            source: Source::Derived(derived),
            access: Access::Scan,
            ..
        } => {
            assert_eq!(derived.name, "t");
            assert!(matches!(derived.node, Node::Query { .. }));
        }
        other => panic!("{other:?}"),
    }
    // Joined each way: held, or the outer side with the table looked up.
    let text = "SELECT a.id, t.y FROM a JOIN (SELECT a_id, y FROM b) t ON t.a_id = a.id";
    let want = sorted(rows_of(&[&[1, 100], &[1, 200], &[2, 300]]));
    for order in [[0, 1], [1, 0]] {
        for reads in [Reads::Held, Reads::Lookups, Reads::Chosen] {
            for budget in [0, u64::MAX] {
                let got = rows_with(&mut tx, text, &given(&order, reads), 16, budget).unwrap();
                assert_eq!(sorted(got), want, "{order:?} {reads:?} {budget}");
            }
        }
    }
    // Outer joins, each way.
    let text = "SELECT a.id, t.y FROM a LEFT JOIN (SELECT a_id, y FROM b WHERE y > 150) t ON t.a_id = a.id";
    assert_eq!(
        sorted(query(&mut tx, text)),
        sorted(vec![
            vec![int(1), int(200)],
            vec![int(2), int(300)],
            vec![int(3), Value::Null],
        ])
    );
    let text = "SELECT t.id, a.id FROM (SELECT id, a_id FROM b) t LEFT JOIN a ON a.id = t.a_id";
    assert_eq!(query(&mut tx, text).len(), 4);
}

#[test]
fn grouped_distinct_and_a_tail() {
    let (_c, _magoi, db) = setup_tables("sql_derived_tail");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let text = "SELECT t.a_id, count(*) FROM (SELECT a_id FROM b) t GROUP BY t.a_id ORDER BY count(*) DESC, t.a_id LIMIT 1";
    assert_eq!(query(&mut tx, text), rows_of(&[&[1, 2]]));
    let text =
        "SELECT DISTINCT t.a_id FROM (SELECT a_id FROM b WHERE a_id IS NOT NULL) t ORDER BY t.a_id";
    assert_eq!(query(&mut tx, text), rows_of(&[&[1], &[2]]));
    // A grouped subquery in `FROM`, and one of one group.
    let text = "SELECT t.k, t.n FROM (SELECT a_id AS k, count(*) AS n FROM b GROUP BY a_id) t WHERE t.n > 1";
    assert_eq!(query(&mut tx, text), rows_of(&[&[1, 2]]));
    let text =
        "SELECT a.id, t.n FROM a, (SELECT count(*) AS n FROM b) t ORDER BY a.id LIMIT 2 OFFSET 1";
    assert_eq!(query(&mut tx, text), rows_of(&[&[2, 4], &[3, 4]]));
    // The opening of step 6: a system table joined to a grouped one of system tables.
    let text = "SELECT t.name, c.n FROM system.tables t JOIN (SELECT table_name, count(*) AS n \
        FROM system.columns GROUP BY table_name) c ON c.table_name = t.name ORDER BY t.name";
    let rows = query(&mut tx, text);
    assert!(rows.contains(&vec![Value::text("a"), int(3)]), "{rows:?}");
}

#[test]
fn nested_an_insert_and_inside_a_subquery() {
    let (_c, _magoi, db) = setup_tables("sql_derived_nested");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // Nested as deep as the parser takes.
    let n = (1..=20)
        .rev()
        .find(|&n| {
            let text = format!(
                "SELECT * FROM {}a{}",
                "(SELECT * FROM ".repeat(n),
                ") t".repeat(n)
            );
            sqlparse::parse(&text).is_ok()
        })
        .unwrap();
    assert_eq!(n, 16);
    let text = format!(
        "SELECT * FROM {}a{} WHERE t.id = 2",
        "(SELECT * FROM ".repeat(n),
        ") t".repeat(n)
    );
    assert_eq!(
        query(&mut tx, &text),
        [[int(2), int(20), Value::text("bob")]]
    );
    // As an `INSERT`'s source.
    let text = "INSERT INTO e SELECT t.id, t.y FROM (SELECT id, y FROM b WHERE y > 250) t";
    assert_eq!(run(&mut tx, text).unwrap().rows_changed(), 2);
    assert_eq!(
        query(&mut tx, "SELECT * FROM e ORDER BY id"),
        rows_of(&[&[3, 300], &[4, 400]])
    );
    // Inside a subquery of an expression, uncorrelated and correlated.
    let text = "SELECT id, (SELECT max(t.y) FROM (SELECT y FROM b) t) FROM a WHERE id = 1";
    assert_eq!(query(&mut tx, text), rows_of(&[&[1, 400]]));
    let text = "SELECT id, (SELECT count(*) FROM (SELECT a_id FROM b) t WHERE t.a_id = a.id) FROM a ORDER BY id";
    assert_eq!(query(&mut tx, text), rows_of(&[&[1, 2], &[2, 1], &[3, 0]]));
    // Parameters, numbered by where they stand: the select item's `?` before the one in
    // `FROM`, though `FROM` is planned first.
    let params = Params::positional([int(1), int(250)]);
    let text = "SELECT t.y + ? FROM (SELECT y FROM b WHERE y > ?) t ORDER BY 1 + t.y";
    assert_eq!(
        query_with(&mut tx, text, &params),
        rows_of(&[&[301], &[401]])
    );
}

/// The first `n` bytes of a span.
trait Cut {
    fn cut(self, n: usize) -> Span;
}

impl Cut for Span {
    fn cut(self, n: usize) -> Span {
        Span::new(self.start, self.start + n)
    }
}

/// A compound in `FROM` (`docs/sql-union-plan.md`, section 7): its columns the first
/// arm's names, its settled types and collations; a column of no type refused at the
/// first arm's item; a compound inside one; and one joined to a table.
#[test]
fn a_compound_in_from() {
    let (_c, _magoi, db) = setup_tables("sql_derived_union");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let text = "SELECT v FROM (SELECT x AS v FROM a UNION SELECT y FROM b WHERE y < 300 \
        UNION SELECT x FROM a) s ORDER BY v DESC";
    assert_eq!(
        query(&mut tx, text),
        rows_of(&[&[200], &[100], &[30], &[20], &[10]])
    );
    // `a.name` is `binary` and `b.name` `nocase`: a written `COLLATE` settles the column,
    // which a `WHERE` on the subquery's column then compares by.
    let text = "SELECT name FROM (SELECT name COLLATE nocase AS name FROM a \
        UNION SELECT name FROM b) s WHERE name = 'ANN'";
    assert_eq!(query(&mut tx, text), [[Value::text("ann")]]);
    let text = "SELECT name FROM (SELECT name FROM a UNION ALL SELECT name COLLATE binary FROM b) s \
        WHERE name = 'ANN'";
    assert_eq!(query(&mut tx, text), [[Value::text("ANN")]]);
    let text = "SELECT name FROM (SELECT name FROM a UNION SELECT name FROM b) s";
    let name = at(text, "name FROM b) s");
    assert_invalid(
        run(&mut tx, text),
        crate::sql::plan::union::OWN,
        Span::new(name.start, name.start + 4),
    );
    // A column no arm types; one a later arm types.
    let text = "SELECT * FROM (SELECT NULL AS n FROM a UNION SELECT NULL FROM b) s";
    assert_invalid(
        run(&mut tx, text),
        "a column of no type in a subquery in FROM: write a CAST",
        first(text, "NULL"),
    );
    let text = "SELECT n FROM (SELECT NULL AS n FROM a UNION SELECT y FROM b) s ORDER BY n";
    let prepared = sql::prepare(text).unwrap();
    let result = sql::execute(&mut tx, &prepared, &Params::new()).unwrap();
    assert_eq!(result.types(), [Some(Type::Integer)]);
    assert_eq!(result.len(), 5);
    // A compound in a compound in `FROM`.
    let text = "SELECT v FROM (SELECT v FROM (SELECT x AS v FROM a UNION ALL SELECT z FROM c) s1 \
        UNION SELECT y FROM b WHERE y > 300) s2 ORDER BY v";
    assert_eq!(
        query(&mut tx, text),
        rows_of(&[&[7], &[8], &[10], &[20], &[30], &[400]])
    );
    // Joined to a table, by the order the planner chooses.
    let text = "SELECT a.id, s.v FROM a JOIN (SELECT a_id AS v FROM b UNION SELECT id FROM c) s \
        ON s.v = a.id ORDER BY a.id";
    assert_eq!(query(&mut tx, text), rows_of(&[&[1, 1], &[2, 2]]));
    // Run once a statement, its rows kept by its number.
    note::runs();
    let text = "SELECT s.v FROM a, (SELECT a_id AS v FROM b UNION SELECT id FROM c) s \
        WHERE s.v = a.id";
    assert_eq!(query(&mut tx, text).len(), 2);
    assert_eq!(note::runs(), 1);
}
