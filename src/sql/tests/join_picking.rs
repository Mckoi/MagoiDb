//! A later table's read (`docs/sql-joins-plan.md`, sections 8 and 9), from the plan's
//! steps, with the reads `Lookups`: held by a scan, held through constant ranges, or
//! looked up through an index whose ranges are made from each outer row; each usable
//! form with an outer column; the rank; collations; INTEGER against REAL; the 64; an
//! index the handle cannot open; a NULL outer value; the two reads of a lookup's ids;
//! and a conjunct looked up from either side. Each against the rows of the same order
//! with every table scanned and held.

use super::joins::{given, sorted};
use super::support::{Sim, rows_with, run, setup_tables};
use crate::model::tables::{Collations, Db, Tx, Value};
use crate::sql::exec::{WALK_FACTOR, note};
use crate::sql::plan::index::{Form, Operand};
use crate::sql::plan::{Access, Node, Reading, Reads, Step};

fn setup(tx: &mut Tx<Sim>) {
    for text in [
        "CREATE TABLE p (id INTEGER PRIMARY KEY, k INTEGER, r REAL, t TEXT, n TEXT COLLATE nocase)",
        "CREATE TABLE q (id INTEGER PRIMARY KEY, k INTEGER, r REAL, t TEXT, n TEXT COLLATE nocase, \
            a INTEGER, b INTEGER)",
        "CREATE INDEX p_k ON p (k)",
        "CREATE INDEX q_k ON q (k)",
        "CREATE INDEX q_r ON q (r)",
        "CREATE INDEX q_t ON q (t)",
        "CREATE INDEX q_n ON q (n)",
        "CREATE INDEX q_a ON q (a)",
        "CREATE UNIQUE INDEX q_ab ON q (a, b)",
        "INSERT INTO p VALUES (1, 1, 1.0, 'a', 'A'), (2, 2, 1.5, 'b', 'b'), \
            (3, NULL, 2.0, NULL, NULL), (4, 3, NULL, 'C', 'c')",
        "INSERT INTO q VALUES (1, 1, 1.0, 'a', 'a', 1, 1), (2, 2, 2.0, 'B', 'B', 1, 2), \
            (3, 2, 3.0, 'c', 'C', 2, 1), (4, 3, NULL, NULL, NULL, 2, 2), \
            (5, NULL, 1.5, 'A', 'A', NULL, NULL)",
    ] {
        run(tx, text).unwrap();
    }
}

/// The steps of the plan of `text` in the order given, with the reads given.
fn steps(tx: &Tx<Sim>, text: &str, order: &[usize], reads: Reads) -> Vec<Step> {
    match super::support::plan_with(tx, text, &given(order, reads)).0 {
        Node::Join { steps, .. } => steps,
        other => panic!("not a join: {other:?}"),
    }
}

/// How a step is read: `scan`, `held <index>` or `lookup <index>`.
fn read_of(step: &Step) -> String {
    match &step.read {
        Reading::Held {
            access: Access::Scan,
            ..
        } => "scan".to_string(),
        Reading::Held {
            access: Access::Index { index, .. },
            ..
        } => format!("held {index}"),
        Reading::Held {
            access: Access::Made { index, .. },
            ..
        } => format!("made {index}"),
        Reading::Held {
            access: Access::Merged(merged),
            ..
        } => format!("merged {merged:?}"),
        Reading::Held {
            access: Access::Skipped(skipped),
            ..
        } => format!("skipped {skipped:?}"),
        Reading::Lookup { index, .. } => format!("lookup {index}"),
    }
}

/// Asserts that the later table of `text`, in the order given, is read as `want`, and
/// that every read gives the rows of the order held.
#[track_caller]
fn assert_read(tx: &mut Tx<Sim>, text: &str, order: &[usize], want: &str) {
    let got = steps(tx, text, order, Reads::Lookups);
    assert_eq!(read_of(&got[1]), want, "{text}");
    let held = rows_with(tx, text, &given(order, Reads::Held), 0, u64::MAX).unwrap();
    for factor in [0, u64::MAX] {
        let looked = rows_with(tx, text, &given(order, Reads::Lookups), factor, u64::MAX);
        assert_eq!(looked.unwrap(), held, "{text} at {factor}");
    }
}

#[test]
fn each_reads_from_the_plan() {
    let (_c, _magoi, db) = setup_tables("sql_join_picking_reads");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    assert_read(
        &mut tx,
        "SELECT p.id, q.id FROM p CROSS JOIN q",
        &[0, 1],
        "scan",
    );
    assert_read(
        &mut tx,
        "SELECT p.id, q.id FROM p JOIN q ON q.a = 2",
        &[0, 1],
        "held q_a",
    );
    assert_read(
        &mut tx,
        "SELECT p.id, q.id FROM p JOIN q ON q.k = p.k",
        &[0, 1],
        "lookup q_k",
    );
    // A system table is scanned and held.
    let text = "SELECT p.id FROM p JOIN system.tables t ON t.name = 'p'";
    assert_read(&mut tx, text, &[0, 1], "scan");
}

#[test]
fn each_usable_form_with_an_outer_column() {
    let (_c, _magoi, db) = setup_tables("sql_join_picking_forms");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    for on in [
        "q.k = p.k",
        "p.k = q.k",
        "q.k < p.k",
        "q.k <= p.k",
        "q.k > p.k",
        "q.k >= p.k",
        "p.k > q.k",
        "p.k <= q.k",
        "q.k BETWEEN p.k AND 5",
        "q.k BETWEEN 1 AND p.k",
        "q.k BETWEEN p.k AND p.k",
        "q.k IN (p.k, 3)",
        "q.k IN (NULL, p.k, p.id)",
    ] {
        let text = format!("SELECT p.id, q.id FROM p JOIN q ON {on}");
        assert_read(&mut tx, &text, &[0, 1], "lookup q_k");
    }
    // The values the template holds: the outer column's place in the joined row.
    let got = steps(
        &tx,
        "SELECT * FROM p JOIN q ON 3 > q.k AND q.k > p.k",
        &[0, 1],
        Reads::Lookups,
    );
    let Reading::Lookup { values, .. } = &got[1].read else {
        panic!("{got:?}");
    };
    assert_eq!(values.len(), 2);
    assert!(
        matches!(values[1].form, Form::Compare { value: 1, .. }),
        "{values:?}"
    );
    // `NOT`, `<>`, `NOT BETWEEN` and `NOT IN` are not usable, and the table is held.
    for on in [
        "q.k <> p.k",
        "NOT (q.k = p.k)",
        "q.k NOT BETWEEN p.k AND 5",
        "q.k NOT IN (p.k)",
    ] {
        let text = format!("SELECT p.id, q.id FROM p JOIN q ON {on}");
        assert_read(&mut tx, &text, &[0, 1], "scan");
    }
}

#[test]
fn the_rank_and_one_walk() {
    let (_c, _magoi, db) = setup_tables("sql_join_picking_rank");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // A unique index with a point on every column first.
    let text = "SELECT p.id, q.id FROM p JOIN q ON q.a = p.id AND q.b = p.k";
    assert_read(&mut tx, text, &[0, 1], "lookup q_ab");
    // A constant and an outer column in one walk: a point, then a bound.
    let text = "SELECT p.id, q.id FROM p JOIN q ON q.a = 1 AND q.b >= p.k";
    assert_read(&mut tx, text, &[0, 1], "lookup q_ab");
    let got = steps(&tx, text, &[0, 1], Reads::Lookups);
    let Reading::Lookup {
        values,
        filter,
        joining,
        ..
    } = &got[1].read
    else {
        panic!("{got:?}");
    };
    assert!(
        matches!(values[0].form, Form::Gives(_)) && values[1].has_outer(),
        "{values:?}"
    );
    assert_eq!((filter, joining), (&None, &None));
    // An expression over outer columns is no value: the table is held, the conjunct
    // joining.
    let text = "SELECT p.id, q.id FROM p JOIN q ON q.k = p.k + 1";
    assert_read(&mut tx, text, &[0, 1], "scan");
    // The 64: an outer column's values counted before equal ones are dropped.
    let values = |v: &str, n: usize| vec![v; n].join(", ");
    let text = format!(
        "SELECT p.id, q.id FROM p JOIN q ON q.a IN ({}) AND q.b IN ({})",
        values("p.id", 8),
        values("p.k", 8)
    );
    let got = steps(&tx, &text, &[0, 1], Reads::Lookups);
    let Reading::Lookup { values: taken, .. } = &got[1].read else {
        panic!("{got:?}");
    };
    assert_eq!(taken.len(), 2);
    assert_read(&mut tx, &text, &[0, 1], "lookup q_ab");
    let text = format!(
        "SELECT p.id, q.id FROM p JOIN q ON q.a IN ({}) AND q.b IN ({})",
        values("p.id", 8),
        values("p.k", 9)
    );
    let got = steps(&tx, &text, &[0, 1], Reads::Lookups);
    let Reading::Lookup {
        index,
        values: taken,
        joining,
        ..
    } = &got[1].read
    else {
        panic!("{got:?}");
    };
    // `q_a` and `q_ab` rank alike on one column of points; the narrower is taken.
    assert_eq!(
        (index.as_str(), taken.len(), joining.is_some()),
        ("q_a", 1, true)
    );
    assert_read(&mut tx, &text, &[0, 1], "lookup q_a");
    // Constants are counted after equal ones are dropped, as for one table.
    let text = format!(
        "SELECT p.id, q.id FROM p JOIN q ON q.a IN ({}) AND q.b IN ({})",
        values("1", 9),
        values("p.k", 64)
    );
    let got = steps(&tx, &text, &[0, 1], Reads::Lookups);
    let Reading::Lookup { values: taken, .. } = &got[1].read else {
        panic!("{got:?}");
    };
    assert_eq!(taken.len(), 2);
    assert!(
        matches!(&taken[1].form, Form::In(list) if list.len() == 64 && matches!(list[0].0, Operand::Outer(_)))
    );
}

#[test]
fn collations_and_numbers() {
    let (_c, _magoi, db) = setup_tables("sql_join_picking_collations");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    for (on, read) in [
        ("q.n = p.n", "lookup q_n"),
        ("q.t = p.t", "lookup q_t"),
        // A written collation that is not the looked-up column's own: no lookup.
        ("q.n = p.n COLLATE binary", "scan"),
        ("q.t = p.t COLLATE nocase", "scan"),
        // One that is: a lookup.
        ("q.t = p.n COLLATE binary", "lookup q_t"),
        ("q.n COLLATE nocase = p.t", "lookup q_n"),
        // An INTEGER joined to a REAL: through the cut, for each outer row.
        ("q.k = p.r", "lookup q_k"),
        ("q.k < p.r", "lookup q_k"),
        ("q.r = p.k", "lookup q_r"),
        ("q.r >= p.k", "lookup q_r"),
    ] {
        let text = format!("SELECT p.id, q.id FROM p JOIN q ON {on}");
        assert_read(&mut tx, &text, &[0, 1], read);
    }
    // `p.r` 1.5 finds no INTEGER by `=`; 1.0 and 2.0 find theirs.
    let text = "SELECT p.id, q.id FROM p JOIN q ON q.k = p.r";
    let got = rows_with(&mut tx, text, &given(&[0, 1], Reads::Lookups), 0, u64::MAX).unwrap();
    let int = |a: i64, b: i64| vec![Value::Integer(a), Value::Integer(b)];
    assert_eq!(got, vec![int(1, 1), int(3, 2), int(3, 3)]);
}

#[test]
fn an_index_the_handle_cannot_open() {
    let (_c, _magoi, db) = setup_tables("sql_join_picking_open");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    tx.commit().unwrap();
    // `h`'s one index leads with the joined column and holds a `nocase` one.
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE h (i INTEGER, n TEXT COLLATE nocase)",
        "CREATE INDEX h_in ON h (i, n)",
        "INSERT INTO h VALUES (1, 'a'), (2, 'B'), (2, 'c'), (9, 'd')",
    ] {
        run(&mut tx, text).unwrap();
    }
    let text = "SELECT p.id, h.i FROM p JOIN h ON h.i = p.k";
    assert_read(&mut tx, text, &[0, 1], "lookup h_in");
    let all = rows_with(&mut tx, text, &given(&[0, 1], Reads::Held), 0, u64::MAX).unwrap();
    tx.commit().unwrap();
    let lacking = Db::with_collations(db.partition(), Collations::new().without("nocase")).unwrap();
    let mut tx = lacking.begin().unwrap();
    // `q_n` and `h_in` cannot be opened: the join on `h.i` is held, and its plan reads no
    // length of `h`, which it takes as a table with no index; the join on `k` still looks
    // up.
    assert_read(&mut tx, text, &[0, 1], "scan");
    for reads in [Reads::Chosen, Reads::Lookups] {
        let choices = crate::sql::plan::Choices {
            order: crate::sql::plan::LoopOrder::Chosen,
            reads,
            lengths: None,
            ..Default::default()
        };
        let got = rows_with(&mut tx, text, &choices, 0, u64::MAX).unwrap();
        assert_eq!(sorted(got), sorted(all.clone()), "{reads:?}");
    }
    let text = "SELECT p.id, q.id FROM p JOIN q ON q.k = p.k";
    assert_read(&mut tx, text, &[0, 1], "lookup q_k");
    let got = steps(
        &tx,
        "SELECT p.id FROM p JOIN q ON q.n = p.t COLLATE binary",
        &[0, 1],
        Reads::Lookups,
    );
    assert_eq!(read_of(&got[1]), "scan");
    // `SELECT DISTINCT *` compares `*`'s TEXT columns by their collations: one the
    // handle lacks is `NoCollation`, at the name of the table that has it.
    let text = "SELECT DISTINCT p.id, h.* FROM p, h";
    let start = text.find("h.*").unwrap();
    let span = crate::sql::Span::new(start, start + 1);
    super::support::assert_name(
        crate::sql::create_plan(
            &tx,
            &crate::sql::prepare(text).unwrap(),
            &crate::sql::Params::new(),
        ),
        crate::sql::NameError::NoCollation,
        "nocase",
        span,
    );
    let text = "SELECT DISTINCT * FROM system.tables, h";
    let span = super::support::at(text, "h");
    super::support::assert_name(
        crate::sql::create_plan(
            &tx,
            &crate::sql::prepare(text).unwrap(),
            &crate::sql::Params::new(),
        ),
        crate::sql::NameError::NoCollation,
        "nocase",
        span,
    );
}

#[test]
fn a_null_outer_value_and_the_two_reads() {
    let (_c, _magoi, db) = setup_tables("sql_join_picking_null");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let text = "SELECT p.id, q.id FROM p JOIN q ON q.k = p.k";
    let choices = given(&[0, 1], Reads::Lookups);
    // By id: `p`'s 4 rows walked, and for each `k` that is not NULL its rows of `q`
    // read by id, 1, 2 and 1; the NULL reads nothing.
    note::take();
    let by_id = rows_with(&mut tx, text, &choices, 0, u64::MAX).unwrap();
    assert_eq!(note::take(), (4, 4));
    // By a walk: each lookup walks `q` from its first id to its last.
    let walked = rows_with(&mut tx, text, &choices, u64::MAX, u64::MAX).unwrap();
    assert_eq!(note::take(), (0, 4 + 1 + 2 + 1));
    assert_eq!(by_id, walked);
    assert_eq!(sorted(by_id.clone()), by_id);
    // The orders and users of the plan's step 3: a lookup of the primary key, one row
    // of `users` read by id for each order.
    for text in [
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)",
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER)",
        "INSERT INTO users VALUES (1, 'Ann'), (2, 'Bob'), (3, 'Cy')",
        "INSERT INTO orders VALUES (10, 1), (11, 3), (12, 3), (13, 2), (14, 1)",
    ] {
        run(&mut tx, text).unwrap();
    }
    let text = "SELECT o.id, u.name FROM orders o JOIN users u ON u.id = o.user_id";
    let got = steps(&tx, text, &[0, 1], Reads::Lookups);
    assert_eq!(read_of(&got[1]), "lookup users_pkey");
    note::take();
    let rows = rows_with(&mut tx, text, &given(&[0, 1], Reads::Lookups), 0, u64::MAX).unwrap();
    assert_eq!(rows.len(), 5);
    assert_eq!(note::take(), (5, 5));
}

#[test]
fn a_conjunct_looked_up_from_either_side() {
    let (_c, _magoi, db) = setup_tables("sql_join_picking_sides");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let text = "SELECT p.id, q.id FROM p JOIN q ON q.k = p.k";
    assert_read(&mut tx, text, &[0, 1], "lookup q_k");
    let got = steps(&tx, text, &[1, 0], Reads::Lookups);
    assert_eq!(read_of(&got[1]), "lookup p_k");
    let held = rows_with(&mut tx, text, &given(&[1, 0], Reads::Held), 0, u64::MAX).unwrap();
    let looked = rows_with(&mut tx, text, &given(&[1, 0], Reads::Lookups), 0, u64::MAX).unwrap();
    assert_eq!(looked, held);
    // In the loops' order: `q`'s rows outside.
    let int = |a: i64, b: i64| vec![Value::Integer(a), Value::Integer(b)];
    assert_eq!(looked, vec![int(1, 1), int(2, 2), int(2, 3), int(4, 4)]);
}

/// An `ON` that names a column's alias (`docs/sql-subqueries-plan.md`, section 5) is
/// looked up as with the column written: the plan is the same, spans aside.
#[test]
fn an_alias_in_an_on_is_looked_up_as_its_column() {
    let (_c, _magoi, db) = setup_tables("sql_join_picking_alias");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let aliased = "SELECT p.k AS j, q.id FROM p JOIN q ON q.k = j";
    let written = "SELECT p.k AS j, q.id FROM p JOIN q ON q.k = p.k";
    let plan = |text: &str| {
        let plan = super::support::plan_with(&tx, text, &given(&[0, 1], Reads::Lookups));
        super::joins::without_spans(&plan)
    };
    assert_eq!(plan(aliased), plan(written));
    assert_eq!(
        read_of(&steps(&tx, aliased, &[0, 1], Reads::Lookups)[1]),
        "lookup q_k"
    );
    assert_eq!(
        sorted(
            rows_with(
                &mut tx,
                aliased,
                &given(&[0, 1], Reads::Lookups),
                0,
                u64::MAX
            )
            .unwrap()
        ),
        sorted(rows_with(&mut tx, written, &given(&[0, 1], Reads::Held), 0, u64::MAX).unwrap())
    );
}

/// A row `=` across two tables (`docs/sql-row-values-plan.md`, section 5) is the `AND`
/// of its pairs: each a joining conjunct a lookup takes, as written out, and a pair that
/// reads one table placed at it. The plan is the same as the pairs', spans aside.
#[test]
fn a_row_equals_is_looked_up_as_its_pairs() {
    let (_c, _magoi, db) = setup_tables("sql_join_picking_rows");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let plan = |tx: &Tx<Sim>, text: &str, order: &[usize]| {
        let plan = super::support::plan_with(tx, text, &given(order, Reads::Lookups));
        super::joins::without_spans(&plan)
    };
    for (rows, written) in [
        (
            "SELECT p.id, q.id FROM p JOIN q ON (q.a, q.b) = (p.id, p.k)",
            "SELECT p.id, q.id FROM p JOIN q ON q.a = p.id AND q.b = p.k",
        ),
        (
            "SELECT p.id, q.id FROM p JOIN q ON (q.a, q.b, q.t) = (p.id, p.k, 'a')",
            "SELECT p.id, q.id FROM p JOIN q ON q.a = p.id AND q.b = p.k AND q.t = 'a'",
        ),
        (
            "SELECT p.id, q.id FROM p, q WHERE p.r > 0 AND (p.k, q.a) = (q.b, 1)",
            "SELECT p.id, q.id FROM p, q WHERE p.r > 0 AND p.k = q.b AND q.a = 1",
        ),
    ] {
        for order in [[0, 1], [1, 0]] {
            assert_eq!(
                plan(&tx, rows, &order),
                plan(&tx, written, &order),
                "{rows}"
            );
        }
        let held = rows_with(&mut tx, written, &given(&[0, 1], Reads::Held), 0, u64::MAX);
        let looked = rows_with(&mut tx, rows, &given(&[0, 1], Reads::Lookups), 0, u64::MAX);
        assert_eq!(sorted(looked.unwrap()), sorted(held.unwrap()), "{rows}");
    }
    let text = "SELECT p.id, q.id FROM p JOIN q ON (q.a, q.b) = (p.id, p.k)";
    assert_read(&mut tx, text, &[0, 1], "lookup q_ab");
    let got = steps(&tx, text, &[0, 1], Reads::Lookups);
    let Reading::Lookup {
        values,
        filter,
        joining,
        ..
    } = &got[1].read
    else {
        panic!("{got:?}");
    };
    assert_eq!((values.len(), filter, joining), (2, &None, &None));
}

/// A point of a constant does not hide a lookup (`docs/sql-conditions-plan.md`, "After the
/// review"): an index that takes an outer column's value comes before one that takes
/// constants alone, whatever their ranks. `q_k`, made before `q_r`, takes `q.k = 2` and
/// is the first of two equal indexes; `q_ab`, unique, takes both its columns' points and
/// outranks every other; an index on a BOOLEAN column takes the bare column's point. In
/// each the lookup is through the index of the joining equality, and the constants'
/// conjuncts stay in its filter. Each against the rows of the order held.
#[test]
fn a_constant_point_does_not_hide_a_lookup() {
    let (_c, _magoi, db) = setup_tables("sql_join_picking_hidden");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    for text in [
        "CREATE TABLE f (id INTEGER PRIMARY KEY, k INTEGER, o BOOLEAN)",
        "CREATE INDEX f_o ON f (o)",
        "CREATE INDEX f_k ON f (k)",
        "INSERT INTO f VALUES (1, 1, TRUE), (2, 2, FALSE), (3, 2, TRUE), (4, 3, NULL)",
    ] {
        run(&mut tx, text).unwrap();
    }
    for (text, want, kept) in [
        (
            "SELECT p.id, q.id FROM p JOIN q ON q.r = p.r AND q.k = 2",
            "lookup q_r",
            1,
        ),
        (
            "SELECT p.id, q.id FROM p JOIN q ON q.r = p.r AND q.a = 1 AND q.b = 2",
            "lookup q_r",
            2,
        ),
        (
            "SELECT p.id, f.id FROM p JOIN f ON f.k = p.k AND f.o",
            "lookup f_k",
            1,
        ),
        (
            "SELECT p.id, f.id FROM p JOIN f ON f.k = p.k AND f.o IS NOT TRUE",
            "lookup f_k",
            1,
        ),
    ] {
        assert_read(&mut tx, text, &[0, 1], want);
        let looked = steps(&tx, text, &[0, 1], Reads::Lookups);
        let Reading::Lookup { filter, .. } = &looked[1].read else {
            panic!("{looked:?}");
        };
        let filter = filter.clone().expect("the constants' conjuncts stay");
        assert_eq!(
            crate::sql::plan::index::conjuncts(filter).len(),
            kept,
            "{text}"
        );
        // The rows are not none, so that the comparison with the order held says something.
        let rows = rows_with(&mut tx, text, &given(&[0, 1], Reads::Lookups), 0, u64::MAX);
        assert!(!rows.unwrap().is_empty(), "{text}");
    }
    // Where no index takes an outer value, the best by the rank, as before.
    let text = "SELECT p.id, q.id FROM p JOIN q ON q.t = p.n COLLATE nocase AND q.k = 2";
    assert_read(&mut tx, text, &[0, 1], "held q_k");
}

/// A lookup through a condition inferred (`docs/sql-conditions-plan.md`, section 8): `q.k
/// = p.k`, from `q.a = p.k AND q.a = q.k`, its value the outer column, through `q_k`, the
/// first of the two equal indexes; and a copy of a constant beside a written lookup, read
/// in its ranges. Each against the rows of the order held.
#[test]
fn an_inferred_condition_looked_up() {
    let (_c, _magoi, db) = setup_tables("sql_join_picking_inferred");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let text = "SELECT p.id, q.id FROM p JOIN q ON q.a = p.k WHERE q.a = q.k";
    assert_read(&mut tx, text, &[0, 1], "lookup q_k");
    let text = "SELECT p.id, q.id FROM p JOIN q ON q.k = p.k WHERE p.k = 2 AND q.a = q.k";
    assert_read(&mut tx, text, &[0, 1], "lookup q_k");
    let looked = steps(&tx, text, &[0, 1], Reads::Lookups);
    let Reading::Lookup { values, .. } = &looked[1].read else {
        panic!("{looked:?}");
    };
    assert!(
        values
            .iter()
            .any(|t| matches!(t.form, Form::Compare { .. })),
        "{values:?}"
    );
}

/// A lookup's ids, and a held table's read through an index, walked where they lie side
/// by side (`docs/sql-heuristics-plan.md`, section 3): each user's three orders written
/// together are walked for each outer row (`192 >= 67`), where by the table's length they
/// were read by id (`192 < 300`); spread, read by id; factors 0 and `u64::MAX` each way;
/// the rows those of the order held.
#[test]
fn a_lookups_ids_side_by_side_walked() {
    let (_c, _magoi, db) = setup_tables("sql_join_picking_span");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE u (id INTEGER PRIMARY KEY, g INTEGER)",
        "CREATE TABLE o (id INTEGER PRIMARY KEY, uid INTEGER, sid INTEGER, v INTEGER)",
        "CREATE INDEX o_uid ON o (uid)",
        "CREATE INDEX o_sid ON o (sid)",
    ] {
        run(&mut tx, text).unwrap();
    }
    let users: Vec<String> = (0..100).map(|i| format!("({i}, {})", i % 10)).collect();
    run(
        &mut tx,
        &format!("INSERT INTO u VALUES {}", users.join(", ")),
    )
    .unwrap();
    // 300 orders: `uid` each user's three written together, `sid` each user's three
    // spread over the table.
    let orders: Vec<String> = (0..300)
        .map(|i| format!("({i}, {}, {}, {})", i / 3, i % 100, i % 7))
        .collect();
    run(
        &mut tx,
        &format!("INSERT INTO o VALUES {}", orders.join(", ")),
    )
    .unwrap();
    let lookups = given(&[0, 1], Reads::Lookups);
    for (text, index, want) in [
        // Ten users, each three orders side by side: walked, 3 rows each.
        (
            "SELECT u.id, o.id FROM u JOIN o ON o.uid = u.id WHERE u.g = 4",
            "lookup o_uid",
            (0, 100 + 30),
        ),
        // The same users' orders spread: read by id, 3 each.
        (
            "SELECT u.id, o.id FROM u JOIN o ON o.sid = u.id WHERE u.g = 4",
            "lookup o_sid",
            (30, 100),
        ),
    ] {
        let got = steps(&tx, text, &[0, 1], Reads::Lookups);
        assert_eq!(read_of(&got[1]), index, "{text}");
        let held =
            sorted(rows_with(&mut tx, text, &given(&[0, 1], Reads::Held), 0, u64::MAX).unwrap());
        note::take();
        let rows = rows_with(&mut tx, text, &lookups, WALK_FACTOR, u64::MAX).unwrap();
        assert_eq!(note::take(), want, "{text}");
        assert_eq!(sorted(rows), held, "{text}");
        for factor in [0, u64::MAX] {
            let rows = rows_with(&mut tx, text, &lookups, factor, u64::MAX).unwrap();
            let (by_id, _) = note::take();
            assert_eq!(by_id == 0, factor == u64::MAX, "{text} at {factor}");
            assert_eq!(sorted(rows), held, "{text} at {factor}");
        }
    }
    // A held table read through an index: user 7's three orders side by side, walked
    // once; spread, read by id.
    for (text, index, want) in [
        (
            "SELECT u.id, o.id FROM u JOIN o ON o.v = u.g WHERE o.uid = 7",
            "held o_uid",
            (0, 100 + 3),
        ),
        (
            "SELECT u.id, o.id FROM u JOIN o ON o.v = u.g WHERE o.sid = 7",
            "held o_sid",
            (3, 100),
        ),
    ] {
        let got = steps(&tx, text, &[0, 1], Reads::Lookups);
        assert_eq!(read_of(&got[1]), index, "{text}");
        let held =
            sorted(rows_with(&mut tx, text, &given(&[0, 1], Reads::Held), 0, u64::MAX).unwrap());
        note::take();
        let rows = rows_with(&mut tx, text, &lookups, WALK_FACTOR, u64::MAX).unwrap();
        assert_eq!(note::take(), want, "{text}");
        assert_eq!(sorted(rows), held, "{text}");
        for factor in [0, u64::MAX] {
            let rows = rows_with(&mut tx, text, &lookups, factor, u64::MAX).unwrap();
            let (by_id, _) = note::take();
            assert_eq!(by_id == 0, factor == u64::MAX, "{text} at {factor}");
            assert_eq!(sorted(rows), held, "{text} at {factor}");
        }
    }
}
