//! What is known of a block's rows (`docs/sql-planner-form-plan.md`, section 10), by hand:
//! each line of the section, a unique index with a nullable column that is not counted, a
//! source under a `LEFT` and a `RIGHT` join's fill, a subquery in `FROM` whose facts
//! the query around it reads, and a grouping's rows in the order of its keys, not of the
//! rows; and the lines of `docs/sql-proofs-plan.md`, section 5: the columns a scope
//! refuses the NULLs of, fixed and equal columns, pinned sources and keys of a join's
//! rows, one row of a join, and a `SELECT DISTINCT`'s order. Each statement is also run
//! and its rows held against what is known of it (`support::check_known`).

use super::support::{Facts, Sim, check_known, query, run, setup_tables};
use crate::model::tables::{Tx, Value};
use crate::sql::expr::Bound;
use crate::sql::plan::block::Blocks;
use crate::sql::plan::known::{self, Known};
use crate::sql::{self, plan};

fn setup(tx: &mut Tx<Sim>) {
    for text in [
        "CREATE TABLE p (id INTEGER PRIMARY KEY, code TEXT NOT NULL COLLATE nocase, \
         n INTEGER, v INTEGER NOT NULL, UNIQUE (code), UNIQUE (n))",
        "CREATE TABLE q (id INTEGER PRIMARY KEY, p_id INTEGER, w TEXT)",
        "CREATE TABLE r (x INTEGER)",
        "CREATE TABLE s (p_id INTEGER PRIMARY KEY, z TEXT)",
        "CREATE TABLE ab (a INTEGER NOT NULL, b INTEGER NOT NULL, c INTEGER, UNIQUE (a, b))",
        "INSERT INTO p VALUES (1, 'a', NULL, 10), (2, 'B', NULL, 20), (3, 'c', 5, 30)",
        "INSERT INTO q VALUES (1, 1, 'x'), (2, 1, 'y'), (3, 9, NULL)",
        "INSERT INTO r VALUES (1), (1)",
        "INSERT INTO s VALUES (1, 'z'), (3, NULL), (7, 'w')",
        "INSERT INTO ab VALUES (1, 10, 0), (1, 20, 1), (2, 10, 2), (3, 30, 3)",
    ] {
        run(tx, text).unwrap();
    }
}

/// What is known of `text`, a query bound; its rows held against it.
fn known_of(tx: &mut Tx<Sim>, text: &str) -> Known {
    let prepared = sql::prepare(text).unwrap();
    let planned = plan::bound_of(tx, &prepared).unwrap();
    let rows = query(tx, text);
    check_known(tx, text, &rows, true, &mut Facts::default());
    known::of(&planned.blocks)
}

/// A unique set of no TEXT column.
fn set(columns: &[usize]) -> Vec<(usize, Option<String>)> {
    columns.iter().map(|&c| (c, None)).collect()
}

#[test]
fn a_tables_row() {
    let (_c, _magoi, db) = setup_tables("sql_known_table");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // NOT NULL as the schema says (a primary key's columns are made NOT NULL); a unique
    // index of NOT NULL columns a set, by the column's collation; `UNIQUE (n)` is not one,
    // `n` being nullable, and it holds two NULLs.
    let k = known_of(&mut tx, "SELECT id, code, n, v FROM p");
    assert_eq!(k.not_null, [true, true, false, true]);
    let mut unique = k.unique.clone();
    unique.sort();
    assert_eq!(unique, [set(&[0]), vec![(1, Some("nocase".to_string()))]]);
    assert!(!k.one_row && k.order.is_empty());
    // A system table: nothing.
    let k = known_of(&mut tx, "SELECT * FROM system.tables");
    assert!(!k.not_null.is_empty() && !k.not_null.contains(&true));
    assert!(k.unique.is_empty());
    // A set some of whose columns are no result column: none; a result column not bare:
    // none.
    assert!(known_of(&mut tx, "SELECT v FROM p").unique.is_empty());
    assert!(known_of(&mut tx, "SELECT id + 0 FROM p").unique.is_empty());
    assert_eq!(known_of(&mut tx, "SELECT v, id FROM p").unique, [set(&[1])]);
}

#[test]
fn a_joined_row() {
    let (_c, _magoi, db) = setup_tables("sql_known_joins");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // Each source's first set, joined together; and `q.id` alone, a key of the rows,
    // which pins `q` and, through `q.p_id = p.id` of the scope, `p` (the proofs plan,
    // section 5).
    let k = known_of(&mut tx, "SELECT p.id, q.id FROM p JOIN q ON q.p_id = p.id");
    assert_eq!(k.not_null, [true, true]);
    assert_eq!(k.unique, [set(&[1]), set(&[0, 1])]);
    // A `LEFT` join's table, filled with NULLs: no column never NULL; the set holds.
    let k = known_of(
        &mut tx,
        "SELECT p.id, q.id FROM p LEFT JOIN q ON q.p_id = p.id",
    );
    assert_eq!(k.not_null, [true, false]);
    assert_eq!(k.unique, [set(&[0, 1])]);
    // A `RIGHT` join fills everything written before it; its `ON`, inside a group `p` is
    // a member of, pins `p` once `q` is pinned.
    let k = known_of(
        &mut tx,
        "SELECT p.id, q.id FROM p RIGHT JOIN q ON q.p_id = p.id",
    );
    assert_eq!(k.not_null, [false, true]);
    assert_eq!(k.unique, [set(&[1]), set(&[0, 1])]);
    // A source with no set: none for the joined row.
    let k = known_of(&mut tx, "SELECT p.id, r.x FROM p, r");
    assert!(k.unique.is_empty());
    // The row itself, before the items: `q` starts at `p`'s four columns; `q.p_id` never
    // NULL, the `ON` of an inner join refusing its NULLs.
    let prepared = sql::prepare("SELECT p.v FROM p JOIN q ON q.p_id = p.id").unwrap();
    let planned = plan::bound_of(&tx, &prepared).unwrap();
    let Blocks::One(block) = &planned.blocks else {
        panic!("one block");
    };
    let row = known::row(block);
    assert_eq!(row.not_null, [true, true, false, true, true, true, false]);
    assert_eq!(row.unique, [set(&[4]), set(&[0, 4])]);
}

#[test]
fn a_blocks_rows() {
    let (_c, _magoi, db) = setup_tables("sql_known_rows");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // Never NULL: a bare column, a constant that is not NULL, `count`.
    let k = known_of(
        &mut tx,
        "SELECT 1, NULL, count(*), max(v), id FROM p GROUP BY id",
    );
    assert_eq!(k.not_null, [true, false, true, false, true]);
    // With no `GROUP BY`, over no rows one group of NULLs: `count` and the constants.
    let k = known_of(
        &mut tx,
        "SELECT count(*), 1, max(id), id FROM p WHERE v < 0",
    );
    assert_eq!(k.not_null, [true, true, false, false]);
    assert!(k.one_row);
    // `DISTINCT`: all the result columns, by its collations.
    let k = known_of(&mut tx, "SELECT DISTINCT code, n FROM p");
    assert_eq!(k.unique, [vec![(0, Some("nocase".to_string())), (1, None)]]);
    // A grouping: its keys, bare and result columns, by the keys' collations; the order
    // of the keys that are result columns, from the first.
    let k = known_of(&mut tx, "SELECT n, id, count(*) FROM p GROUP BY id, n");
    assert_eq!(k.unique, [vec![(1, None), (0, None)]]);
    assert_eq!(k.order, [(1, None), (0, None)]);
    let k = known_of(
        &mut tx,
        "SELECT code, count(*) FROM q, p GROUP BY code, q.id",
    );
    assert!(k.unique.is_empty());
    assert_eq!(k.order, [(0, Some("nocase".to_string()))]);
    // A key no result column: no set, and no order from it on.
    let k = known_of(&mut tx, "SELECT count(*) FROM p GROUP BY n");
    assert!(k.unique.is_empty() && k.order.is_empty());
    // A key of an expression: an order, by the item that is the same, but no set.
    let k = known_of(&mut tx, "SELECT n + 1, count(*) FROM p GROUP BY n + 1");
    assert!(k.unique.is_empty());
    assert_eq!(k.order, [(0, None)]);
    // Under `DISTINCT`, the order of its result columns, not of the keys (the proofs
    // plan, section 5).
    let k = known_of(&mut tx, "SELECT DISTINCT n FROM p GROUP BY n");
    assert_eq!(k.order, [(0, None)]);
    // A plain query: no order.
    assert!(known_of(&mut tx, "SELECT id FROM p").order.is_empty());
}

#[test]
fn a_groupings_rows_come_in_the_order_of_its_keys() {
    let (_c, _magoi, db) = setup_tables("sql_known_order");
    let mut tx = db.begin().unwrap();
    // Keys written out of their order, a NULL among them, and TEXT whose `nocase` order is
    // not its `binary` one: the groups come in the keys' order, not the rows'.
    for text in [
        "CREATE TABLE g (id INTEGER PRIMARY KEY, k INTEGER, t TEXT COLLATE nocase)",
        "INSERT INTO g VALUES (1, 3, 'b'), (2, NULL, 'A'), (3, 1, 'a'), (4, 2, 'C'), (5, NULL, 'B')",
    ] {
        run(&mut tx, text).unwrap();
    }
    for (text, want) in [
        (
            "SELECT k, count(*) FROM g GROUP BY k",
            vec![
                vec![Value::Null, Value::Integer(2)],
                vec![Value::Integer(1), Value::Integer(1)],
                vec![Value::Integer(2), Value::Integer(1)],
                vec![Value::Integer(3), Value::Integer(1)],
            ],
        ),
        (
            "SELECT t, count(*) FROM g GROUP BY t",
            vec![
                vec![Value::text("A"), Value::Integer(2)],
                vec![Value::text("b"), Value::Integer(2)],
                vec![Value::text("C"), Value::Integer(1)],
            ],
        ),
    ] {
        let rows = query(&mut tx, text);
        assert_eq!(rows, want, "{text}");
        let mut facts = Facts::default();
        check_known(&tx, text, &rows, true, &mut facts);
        assert_eq!(facts.order, 1, "{text}");
    }
    // In `binary`, the second's rows are not in order: the key's collation is the one
    // known.
    let k = known_of(&mut tx, "SELECT t, count(*) FROM g GROUP BY t");
    assert_eq!(k.order, [(0, Some("nocase".to_string()))]);
}

#[test]
fn one_row_at_most() {
    let (_c, _magoi, db) = setup_tables("sql_known_one_row");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    for (text, one) in [
        ("SELECT v FROM p WHERE id = 3", true),
        ("SELECT v FROM p WHERE 3 = id AND v > 0", true),
        ("SELECT v FROM p WHERE code = 'A'", true),
        // Another collation than the column's own: not held to one value.
        ("SELECT v FROM p WHERE code = 'A' COLLATE binary", false),
        // A column of no set, or a range.
        ("SELECT v FROM p WHERE n = 5", false),
        ("SELECT v FROM p WHERE id > 2", false),
        ("SELECT v FROM p LIMIT 1", true),
        ("SELECT v FROM p LIMIT 0", true),
        ("SELECT v FROM p LIMIT 2", false),
        ("SELECT max(v) FROM p", true),
        ("SELECT max(v) FROM p GROUP BY n", false),
        // Of a join, every source pinned by its fixed columns (the proofs plan, section
        // 5).
        ("SELECT p.v FROM p JOIN q ON q.id = 1 WHERE p.id = 1", true),
        (
            "SELECT p.v FROM p JOIN q ON q.p_id = 1 WHERE p.id = 1",
            false,
        ),
    ] {
        assert_eq!(known_of(&mut tx, text).one_row, one, "{text}");
    }
    // Held by a captured value: the subquery's own block.
    let text = "SELECT (SELECT v FROM p WHERE p.id = q.p_id) FROM q";
    let prepared = sql::prepare(text).unwrap();
    let planned = plan::bound_of(&tx, &prepared).unwrap();
    let Blocks::One(block) = &planned.blocks else {
        panic!("one block");
    };
    let Bound::Scalar(sub) = &block.output[0].value else {
        panic!("a subquery");
    };
    assert!(known::of(sub.bound.as_ref().unwrap()).one_row);
}

#[test]
fn a_compound_and_a_subquery_in_from() {
    let (_c, _magoi, db) = setup_tables("sql_known_compounds");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // Never NULL where it is in every arm; all the columns unique under `UNION` alone.
    let k = known_of(&mut tx, "SELECT id FROM p UNION SELECT id FROM q");
    assert_eq!((k.not_null, k.unique), (vec![true], vec![set(&[0])]));
    let k = known_of(&mut tx, "SELECT id FROM p UNION ALL SELECT id FROM q");
    assert!(k.unique.is_empty());
    let k = known_of(&mut tx, "SELECT id FROM p UNION SELECT n FROM p");
    assert_eq!(k.not_null, [false]);
    let k = known_of(
        &mut tx,
        "SELECT code FROM p WHERE id = 1 UNION SELECT code FROM p ORDER BY 1 + 0 LIMIT 1",
    );
    assert_eq!(k.unique, [vec![(0, Some("nocase".to_string()))]]);
    assert!(!k.one_row);
    // A subquery in `FROM`: its facts, its result columns the source's columns, which the
    // query around reads.
    let k = known_of(&mut tx, "SELECT d.v, d.id FROM (SELECT id, v FROM p) AS d");
    assert_eq!((k.not_null, k.unique), (vec![true, true], vec![set(&[1])]));
    let k = known_of(
        &mut tx,
        "SELECT d.v FROM (SELECT id, v FROM p) AS d WHERE d.id = 1",
    );
    assert!(k.one_row);
    let k = known_of(
        &mut tx,
        "SELECT d.c FROM (SELECT count(*) AS c FROM q) AS d",
    );
    assert_eq!(k.not_null, [true]);
}

/// The row of the first block of `text`, bound.
fn row_of(tx: &Tx<Sim>, text: &str) -> known::Row {
    let prepared = sql::prepare(text).unwrap();
    let planned = plan::bound_of(tx, &prepared).unwrap();
    let Blocks::One(block) = &planned.blocks else {
        panic!("one block");
    };
    known::row(block)
}

/// Whether `set` is a key of the rows of the first block of `text`.
fn is_key(tx: &Tx<Sim>, text: &str, set: &[(usize, Option<String>)]) -> bool {
    let prepared = sql::prepare(text).unwrap();
    let planned = plan::bound_of(tx, &prepared).unwrap();
    let Blocks::One(block) = &planned.blocks else {
        panic!("one block");
    };
    known::key(block, set)
}

fn nocase() -> Option<String> {
    Some("nocase".to_string())
}

/// Refused NULLs (the proofs plan, section 5): a column a conjunct of the scope refuses
/// the NULLs of is never NULL, though nullable or filled; an `ON` inside a group is no
/// part of the scope.
#[test]
fn a_column_the_scope_refuses_the_nulls_of() {
    let (_c, _magoi, db) = setup_tables("sql_known_refused");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    for (text, want) in [
        ("SELECT n FROM p WHERE n > 1", vec![true]),
        ("SELECT n FROM p WHERE n + 1 IN (6, 7)", vec![true]),
        ("SELECT n FROM p WHERE n IS NULL OR n > 1", vec![false]),
        ("SELECT n FROM p WHERE coalesce(n, 0) = 0", vec![false]),
        (
            "SELECT q.w FROM p LEFT JOIN q ON q.p_id = p.id WHERE q.w = 'x'",
            vec![true],
        ),
        (
            "SELECT q.w FROM p LEFT JOIN q ON q.p_id = p.id AND q.w = 'x'",
            vec![false],
        ),
        ("SELECT q.p_id FROM p JOIN q ON q.p_id = p.id", vec![true]),
        (
            "SELECT p.n, q.w FROM p, q WHERE p.n = 5 AND q.w IS NOT NULL",
            vec![true, true],
        ),
    ] {
        assert_eq!(known_of(&mut tx, text).not_null, want, "{text}");
    }
}

/// Fixed and equal columns: `c = k` of the scope, `k` a constant not NULL or a captured
/// value, in the comparison's collation; a class of the scope's equalities carrying it to
/// its members in the class's collation alone.
#[test]
fn fixed_and_equal_columns() {
    let (_c, _magoi, db) = setup_tables("sql_known_fixed");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let row = row_of(&tx, "SELECT v FROM p WHERE v = 10 AND n = NULL");
    assert_eq!(row.fixed, [(3, None)]);
    let row = row_of(&tx, "SELECT v FROM p WHERE code = 'a'");
    assert_eq!(row.fixed, [(1, nocase())]);
    let row = row_of(&tx, "SELECT v FROM p WHERE code = 'a' COLLATE binary");
    assert_eq!(row.fixed, [(1, Some("binary".to_string()))]);
    // `p` starts at 0, `q` at 4: `q.p_id` fixed through the class.
    let text = "SELECT p.v FROM p JOIN q ON q.p_id = p.id WHERE p.id = 1";
    let row = row_of(&tx, text);
    assert_eq!(row.fixed, [(0, None), (5, None)]);
    assert_eq!(row.classes, [(None, vec![5, 0])]);
    // In another collation than the class's: not carried.
    let text = "SELECT p.v FROM p JOIN q ON q.w = p.code COLLATE binary WHERE p.code = 'a'";
    let row = row_of(&tx, text);
    assert_eq!(row.fixed, [(1, nocase())]);
    // A captured value: one value for each run.
    let text = "SELECT (SELECT v FROM p WHERE p.id = q.p_id) FROM q";
    let prepared = sql::prepare(text).unwrap();
    let planned = plan::bound_of(&tx, &prepared).unwrap();
    let Blocks::One(block) = &planned.blocks else {
        panic!("one block");
    };
    let Bound::Scalar(sub) = &block.output[0].value else {
        panic!("a subquery");
    };
    let Some(Blocks::One(inner)) = &sub.bound else {
        panic!("one block");
    };
    assert_eq!(known::row(inner).fixed, [(0, None)]);
    for text in [
        "SELECT v FROM p WHERE v = 10 AND n = NULL",
        "SELECT p.v FROM p JOIN q ON q.p_id = p.id WHERE p.id = 1",
    ] {
        known_of(&mut tx, text);
    }
}

/// Pinned sources and keys: a source pinned where a unique set of it is in the set, fixed,
/// equal by a class to a pinned source's column, held by `c = e` of the scope, or, filled,
/// by its `ON`; a unique index of a nullable column no set, half a key no pin, another
/// collation no pin.
#[test]
fn pinned_sources_and_keys_of_a_joins_rows() {
    let (_c, _magoi, db) = setup_tables("sql_known_pinned");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let id = [(0, None)];
    for (text, key) in [
        // `s` starts at 4: pinned by its `ON`, a `LEFT` join's.
        ("SELECT p.v FROM p LEFT JOIN s ON s.p_id = p.id", true),
        // `q` held by `q.p_id`, which is no set of it.
        ("SELECT p.v FROM p LEFT JOIN q ON q.p_id = p.id", false),
        ("SELECT p.v FROM p LEFT JOIN q ON q.id = p.n", true),
        ("SELECT p.v FROM p LEFT JOIN q ON q.id = p.n + 1", true),
        // Half of `ab`'s key, then all of it.
        ("SELECT p.v FROM p LEFT JOIN ab ON ab.a = p.id", false),
        (
            "SELECT p.v FROM p LEFT JOIN ab ON ab.a = p.id AND ab.b = p.v",
            true,
        ),
        // `o.n`'s unique index admits several NULLs: no set.
        ("SELECT p.v FROM p LEFT JOIN p AS o ON o.n = p.n", false),
        // A filled source pinned by the `WHERE`, in its set's collation alone.
        (
            "SELECT p.v FROM p LEFT JOIN p AS o ON o.v > p.v WHERE o.code = 'a'",
            true,
        ),
        (
            "SELECT p.v FROM p LEFT JOIN p AS o ON o.v > p.v WHERE o.code = 'a' COLLATE binary",
            false,
        ),
        // Inner joins: by a class of the scope, or by an `ON`'s `c = e`.
        ("SELECT p.v FROM p JOIN s ON s.p_id = p.id", true),
        ("SELECT p.v FROM p, s WHERE p.id = s.p_id", true),
        ("SELECT p.v FROM p, s WHERE s.p_id = p.v - 9", true),
        ("SELECT p.v FROM p, s WHERE s.p_id > p.id", false),
        // A `RIGHT` join: `p` is filled; `s` is not pinned by `p.id`.
        ("SELECT p.v FROM p RIGHT JOIN s ON s.p_id = p.id", false),
    ] {
        assert_eq!(is_key(&tx, text, &id), key, "{text}");
        known_of(&mut tx, text);
    }
    // The `RIGHT` join's other way: `s.p_id`, at 4, pins `s`, then `p` by its `ON`.
    let text = "SELECT p.v FROM p RIGHT JOIN s ON s.p_id = p.id";
    assert!(is_key(&tx, text, &[(4, None)]));
    // A set in another collation than the set's is no key.
    let text = "SELECT p.v FROM p LEFT JOIN s ON s.p_id = p.id";
    assert!(is_key(&tx, text, &[(1, nocase())]));
    assert!(!is_key(&tx, text, &[(1, Some("binary".to_string()))]));
    // The row's unique sets: each source's that is a key, and the sets joined.
    let row = row_of(&tx, "SELECT p.v FROM p LEFT JOIN s ON s.p_id = p.id");
    assert_eq!(
        row.unique,
        [
            vec![(0, None)],
            vec![(1, nocase())],
            vec![(0, None), (4, None)]
        ]
    );
    let k = known_of(
        &mut tx,
        "SELECT p.code, p.id, s.z FROM p LEFT JOIN s ON s.p_id = p.id",
    );
    assert_eq!(k.unique, [vec![(1, None)], vec![(0, nocase())]]);
}

/// One row of a join: every source pinned by its fixed columns alone; and a `SELECT
/// DISTINCT`'s rows in the order of its result columns, by its collations, over a grouping
/// too.
#[test]
fn one_row_of_a_join_and_a_distincts_order() {
    let (_c, _magoi, db) = setup_tables("sql_known_single");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    for (text, single) in [
        ("SELECT p.v FROM p, s WHERE p.id = 1 AND s.p_id = 1", true),
        (
            "SELECT p.v FROM p, s WHERE p.id = 1 AND s.p_id = p.id",
            true,
        ),
        (
            "SELECT p.v FROM p LEFT JOIN s ON s.p_id = p.id WHERE p.id = 3",
            true,
        ),
        (
            "SELECT p.v FROM p LEFT JOIN q ON q.p_id = p.id WHERE p.id = 1",
            false,
        ),
        ("SELECT p.v FROM p, r WHERE p.id = 1", false),
    ] {
        assert_eq!(row_of(&tx, text).single, single, "{text}");
        assert_eq!(known_of(&mut tx, text).one_row, single, "{text}");
    }
    for text in [
        "SELECT DISTINCT code, v FROM p",
        "SELECT DISTINCT q.w, p.code FROM p, q",
        "SELECT DISTINCT count(*), n FROM p GROUP BY v",
    ] {
        let rows = query(&mut tx, text);
        let mut facts = Facts::default();
        check_known(&tx, text, &rows, true, &mut facts);
        assert_eq!(facts.order, 1, "{text}");
    }
    let k = known_of(&mut tx, "SELECT DISTINCT code, v FROM p");
    assert_eq!(k.order, [(0, nocase()), (1, None)]);
}
