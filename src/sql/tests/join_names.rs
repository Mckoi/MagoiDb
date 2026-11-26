//! Names over several sources (`docs/sql-joins-plan.md`, section 4), line by line: a
//! qualifier by the rule, an alias hiding the stored name, two sources of one name, a
//! bare name among every source's columns, an alias of a select item, and what an `ON`
//! sees.

use super::joins::{abc, rows_of, sorted};
use super::support::{Sim, assert_invalid, assert_name, at, first, query, run, setup_tables};
use crate::model::tables::{Tx, Value};
use crate::sql::NameError;
use crate::sql::plan::join::AFTER_ON;

fn setup(tx: &mut Tx<Sim>) {
    abc(tx);
    run(tx, "CREATE TABLE p (k INTEGER, \"Name\" TEXT)").unwrap();
    run(tx, "CREATE TABLE q (name TEXT)").unwrap();
    run(tx, "INSERT INTO p VALUES (1, 'P')").unwrap();
    run(tx, "INSERT INTO q VALUES ('Q')").unwrap();
}

#[test]
fn a_qualifier_by_the_rule() {
    let (_c, _magoi, db) = setup_tables("sql_join_names_qualifier");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // Another case, unquoted; quoted, exactly.
    let text = "SELECT A.x, \"b\".y FROM a JOIN b ON b.a_id = a.id WHERE B.id = 3";
    assert_eq!(query(&mut tx, text), rows_of(&[&[20, 300]]));
    let text = "SELECT \"A\".x FROM a, b";
    assert_name(
        run(&mut tx, text),
        NameError::NoTable,
        "A",
        at(text, "\"A\""),
    );
    // An alias hides the stored name; `t.*` is found by the same rule.
    let text = "SELECT a.id FROM a AS t, b";
    assert_name(
        run(&mut tx, text),
        NameError::NoTable,
        "a",
        first(text, "a"),
    );
    let text = "SELECT T.* FROM a AS t, b WHERE b.id = 1";
    assert_eq!(
        sorted(query(&mut tx, text)),
        rows_of(&[&[1, 10], &[2, 20], &[3, 30]])
    );
    let text = "SELECT nope.* FROM a, b";
    assert_name(
        run(&mut tx, text),
        NameError::NoTable,
        "nope",
        at(text, "nope"),
    );
    // A column of the source the qualifier finds, and none of another's.
    let text = "SELECT a.y FROM a, b";
    assert_name(run(&mut tx, text), NameError::NoColumn, "y", at(text, "y"));
}

#[test]
fn two_sources_of_one_name() {
    let (_c, _magoi, db) = setup_tables("sql_join_names_two");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let what = "two tables of one name in FROM: give one an alias";
    // A table called `tables` and `system.tables` both go by `tables`.
    run(&mut tx, "CREATE TABLE tables (n INTEGER)").unwrap();
    let text = "SELECT * FROM tables, system.tables";
    assert_invalid(run(&mut tx, text), what, at(text, "tables"));
    let text = "SELECT * FROM tables, system.tables s";
    assert!(run(&mut tx, text).unwrap().is_empty());
    // An alias that is another source's stored name.
    let text = "SELECT * FROM a b, b";
    assert_invalid(run(&mut tx, text), what, at(text, "b"));
    let text = "SELECT * FROM a b, b a";
    assert_eq!(query(&mut tx, text).len(), 12);
}

#[test]
fn a_bare_name_among_every_source() {
    let (_c, _magoi, db) = setup_tables("sql_join_names_bare");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // One table has it: taken from that table, wherever it is written.
    let text = "SELECT x, y FROM a JOIN b ON a_id = id";
    super::support::assert_name(
        run(&mut tx, text),
        NameError::Ambiguous,
        "id",
        at(text, "id"),
    );
    let text = "SELECT x, y FROM a JOIN b ON a_id = a.id WHERE x = 20";
    assert_eq!(query(&mut tx, text), rows_of(&[&[20, 300]]));
    // A name two tables have is ambiguous in each part.
    for (text, name) in [
        ("SELECT id FROM a, b", "id"),
        ("SELECT a.x FROM a JOIN b ON id = 1", "id"),
        ("SELECT a.x FROM a, b WHERE id = 1", "id"),
        ("SELECT count(*) FROM a, b GROUP BY id", "id"),
        (
            "SELECT count(*) FROM a, b GROUP BY a.id HAVING max(id) > 0",
            "id",
        ),
    ] {
        assert_name(
            run(&mut tx, text),
            NameError::Ambiguous,
            name,
            at(text, name),
        );
    }
    // An exact spelling in one table is taken over another case in a second; with none
    // spelled so, two that match without regard to case are ambiguous.
    let text = "SELECT Name FROM p, q";
    assert_eq!(query(&mut tx, text), vec![vec![Value::text("P")]]);
    let text = "SELECT name FROM p, q";
    assert_eq!(query(&mut tx, text), vec![vec![Value::text("Q")]]);
    let text = "SELECT NAME FROM p, q";
    assert_name(
        run(&mut tx, text),
        NameError::Ambiguous,
        "NAME",
        at(text, "NAME"),
    );
    let text = "SELECT \"NAME\" FROM p, q";
    assert_name(
        run(&mut tx, text),
        NameError::NoColumn,
        "NAME",
        at(text, "\"NAME\""),
    );
}

#[test]
fn an_alias_of_a_select_item() {
    let (_c, _magoi, db) = setup_tables("sql_join_names_alias");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // A whole sort key finds the alias before an ambiguous column.
    let text = "SELECT a.id, b.id FROM a, b WHERE b.a_id = a.id ORDER BY id";
    assert_name(
        run(&mut tx, text),
        NameError::Ambiguous,
        "id",
        at(text, "id"),
    );
    let text = "SELECT a.id AS id, b.id FROM a, b WHERE b.a_id = a.id ORDER BY id DESC";
    assert_eq!(query(&mut tx, text)[0][0], Value::Integer(2));
    // Inside a key a column is looked for first, and `Ambiguous` is not passed over.
    let text = "SELECT a.id AS id, b.id FROM a, b ORDER BY id + 0";
    assert_name(
        run(&mut tx, text),
        NameError::Ambiguous,
        "id",
        at(text, "id"),
    );
    let text = "SELECT a.id AS id, count(*) FROM a, b GROUP BY id";
    assert_name(
        run(&mut tx, text),
        NameError::Ambiguous,
        "id",
        at(text, "id"),
    );
    // An `ON` finds an alias too, after a column (`docs/sql-subqueries-plan.md`,
    // section 5): the same rows as the item written out.
    let text = "SELECT a.x AS w FROM a JOIN b ON w = 10";
    let written = "SELECT a.x AS w FROM a JOIN b ON a.x = 10";
    assert_eq!(query(&mut tx, text), query(&mut tx, written));
}

#[test]
fn what_an_on_sees() {
    let (_c, _magoi, db) = setup_tables("sql_join_names_on");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // A later table: `NoTable` with a qualifier, `NoColumn` without.
    let text = "SELECT * FROM a JOIN b ON c.b_id = b.id JOIN c ON TRUE";
    assert_name(
        run(&mut tx, text),
        NameError::NoTable,
        "c",
        first(text, "c"),
    );
    let text = "SELECT * FROM a JOIN b ON z = 1 JOIN c ON TRUE";
    assert_name(run(&mut tx, text), NameError::NoColumn, "z", at(text, "z"));
    // A bare name a later table also has is not ambiguous in an earlier `ON`: `p`'s
    // `Name` and `q`'s `name`.
    let text = "SELECT p.k, a.id FROM p JOIN a ON NAME = 'P' AND a.id = p.k JOIN q ON TRUE";
    assert_eq!(query(&mut tx, text), rows_of(&[&[1, 1]]));
    let text = "SELECT p.k FROM p JOIN a ON a.id = p.k JOIN q ON TRUE WHERE NAME = 'P'";
    assert_name(
        run(&mut tx, text),
        NameError::Ambiguous,
        "NAME",
        at(text, "NAME"),
    );
    // The table before a comma, and its own table.
    let text = "SELECT a.id, b.id FROM a, b JOIN c ON c.b_id = b.id AND a.id = c.id";
    assert_eq!(sorted(query(&mut tx, text)), rows_of(&[&[1, 1], &[2, 3]]));
    // The select items and the `WHERE` see every source.
    let text = "SELECT z FROM a JOIN b ON b.a_id = a.id JOIN c ON c.b_id = b.id WHERE z > 7";
    assert_eq!(query(&mut tx, text), rows_of(&[&[8]]));
}

/// An `ON` finds a select item's alias (`docs/sql-subqueries-plan.md`, section 5,
/// assumption 26): of an item on an earlier table, on the join's own and on a later one,
/// and in a `LEFT` join's `ON`, each giving the rows of the item written out.
#[test]
fn an_on_finds_a_select_items_alias() {
    let (_c, _magoi, db) = setup_tables("sql_join_names_on_alias");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let pairs = [
        (
            "SELECT a.x AS k, b.id FROM a JOIN b ON b.a_id * 10 = k",
            "SELECT a.x AS k, b.id FROM a JOIN b ON b.a_id * 10 = a.x",
        ),
        (
            "SELECT b.y AS k, a.id FROM a JOIN b ON k > 150 AND b.a_id = a.id",
            "SELECT b.y AS k, a.id FROM a JOIN b ON b.y > 150 AND b.a_id = a.id",
        ),
        // The alias of an item on a table written after the `ON`: a name of the query,
        // not of a table, and its conjunct placed where that table is read.
        (
            "SELECT c.z AS k, a.id, b.id FROM a JOIN b ON b.a_id = a.id AND k > 6                 JOIN c ON c.b_id = b.id",
            "SELECT c.z AS k, a.id, b.id FROM a JOIN b ON b.a_id = a.id                 JOIN c ON c.b_id = b.id WHERE c.z > 6",
        ),
        (
            "SELECT a.id, b.y AS k FROM a LEFT JOIN b ON b.a_id = a.id AND k > 150",
            "SELECT a.id, b.y AS k FROM a LEFT JOIN b ON b.a_id = a.id AND b.y > 150",
        ),
        // An inner join's `ON` that reads a later outer join's table sees its NULLs, as
        // the `WHERE` would.
        (
            "SELECT c.z AS k, a.id, b.id FROM a JOIN b ON b.a_id = a.id AND k > 6                 LEFT JOIN c ON c.b_id = b.id",
            "SELECT c.z AS k, a.id, b.id FROM a JOIN b ON b.a_id = a.id                 LEFT JOIN c ON c.b_id = b.id WHERE c.z > 6",
        ),
    ];
    for (aliased, written) in pairs {
        let want = sorted(query(&mut tx, written));
        assert!(!want.is_empty(), "{written}");
        assert_eq!(sorted(query(&mut tx, aliased)), want, "{aliased}");
    }
}

/// An `ON` inside a group, an outer join's own or one before a `RIGHT JOIN`, decides
/// which of the group's rows match, so it cannot read a table written after it: through
/// an alias, or a subquery that captures one, it is refused, at the `ON`, as SQLite
/// refuses each (`ON clause references tables to its right`). Placed after the group, as
/// the review found it, it dropped the rows that matched nothing.
#[test]
fn an_outer_joins_on_reads_no_later_table() {
    let (_c, _magoi, db) = setup_tables("sql_join_names_on_after");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let cases = [
        (
            "SELECT c.z AS w, a.id FROM a LEFT JOIN b ON b.a_id = a.id AND w > 6, c",
            "b.a_id = a.id AND w > 6",
        ),
        (
            "SELECT c.z AS w FROM a RIGHT JOIN b ON b.a_id = a.id AND w > 6, c",
            "b.a_id = a.id AND w > 6",
        ),
        (
            "SELECT c.z AS w FROM a JOIN b ON b.a_id = a.id AND w > 6 RIGHT JOIN c ON c.b_id = b.id",
            "b.a_id = a.id AND w > 6",
        ),
        (
            "SELECT c.z AS w FROM a JOIN b ON w > 6 RIGHT JOIN p ON p.k = a.id, c",
            "w > 6",
        ),
        (
            "SELECT c.z AS w, a.id FROM a LEFT JOIN b ON EXISTS (SELECT 1 FROM c d WHERE d.z = w AND d.b_id = b.id) JOIN c ON c.b_id = b.id",
            "EXISTS (SELECT 1 FROM c d WHERE d.z = w AND d.b_id = b.id)",
        ),
    ];
    for (text, on) in cases {
        assert_invalid(run(&mut tx, text), AFTER_ON, at(text, on));
    }
    // The `LEFT JOIN` without the alias keeps every row of `a`.
    let text = "SELECT a.id, b.id FROM a LEFT JOIN b ON b.a_id = a.id AND b.y > 150";
    assert_eq!(query(&mut tx, text).len(), 3);
}
