//! The new reads (`docs/sql-new-reads-plan.md`) of one table under each clause a query puts
//! around them: several indexes (section 11) and a read past a first column (section 12) under
//! a window, a sort, a `DISTINCT` and a grouping, and where neither may be taken; an index read
//! alone (section 14) under a `DISTINCT`, as a made read and as a fallback carried on, and in
//! its order with no `LIMIT` for each type; counts, ends and hops (sections 9 and 10) at the
//! edges of what answers them. Each case says what its plan holds and what it does not, and
//! gives the rows of the reference (`NewReads::NONE`), in order.

use super::new_reads::{alone_table, cost_of, forced, lines, query_with_choices, rows_read};
use super::support::{Sim, plan_with, query, run, setup_tables};
use crate::model::tables::{Tx, Value};
use crate::sql::exec::{self, Factor, note};
use crate::sql::plan::{Choices, InOrder, NewReads, Node, Tuning};

fn reference() -> Choices {
    Choices {
        new_reads: Some(NewReads::NONE),
        ..Choices::default()
    }
}

/// `text`'s plan under `choices` holds a line that holds each of `has` and none that holds any
/// of `lacks`, and gives the reference's rows, in order: how many.
#[track_caller]
fn check(tx: &mut Tx<Sim>, text: &str, choices: &Choices, has: &[&str], lacks: &[&str]) -> usize {
    let got = lines(tx, text, choices);
    for part in has {
        assert!(
            got.iter().any(|l| l.contains(part)),
            "{text}\nno {part}: {got:#?}"
        );
    }
    for part in lacks {
        assert!(
            !got.iter().any(|l| l.contains(part)),
            "{text}\na {part}: {got:#?}"
        );
    }
    let want = query_with_choices(tx, text, &reference());
    assert_eq!(query_with_choices(tx, text, choices), want, "{text}");
    assert_eq!(
        rows_read(tx, text, choices).0.as_ref(),
        Ok(&want),
        "{text}, by id"
    );
    want.len()
}

/// `m`, 400 rows: `a` the id modulo 10, `b` modulo 7, `c` 5, `d` 3, `e` 4, each indexed, `v` the
/// id; and `j`, two rows.
fn several(tx: &mut Tx<Sim>) {
    let rows: Vec<String> = (1..=400)
        .map(|i| {
            format!(
                "({i}, {}, {}, {}, {}, {}, {i})",
                i % 10,
                i % 7,
                i % 5,
                i % 3,
                i % 4
            )
        })
        .collect();
    for text in [
        "CREATE TABLE m (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, c INTEGER, d INTEGER, \
         e INTEGER, v INTEGER)",
        "CREATE INDEX m_a ON m (a)",
        "CREATE INDEX m_b ON m (b)",
        "CREATE INDEX m_c ON m (c)",
        "CREATE INDEX m_d ON m (d)",
        "CREATE INDEX m_e ON m (e)",
        &format!("INSERT INTO m VALUES {}", rows.join(", ")),
        "CREATE TABLE j (k INTEGER)",
        "INSERT INTO j VALUES (1), (2)",
    ] {
        run(tx, text).unwrap_or_else(|e| panic!("{text}: {e:?}"));
    }
}

/// Section 11 under each clause; the cap of `MERGED_INDEXES`, four; two parts of one family,
/// and an arm whose value is read when the read opens, not taken; two ranges of one index that
/// overlap, each row once; and an `AND` of which one part is empty, no row read.
#[test]
fn several_indexes_under_each_clause() {
    let (_c, _magoi, db) = setup_tables("sql_read_forms_merged");
    let mut tx = db.begin().unwrap();
    several(&mut tx);
    let forced = forced();
    for (text, has) in [
        (
            "SELECT id FROM m WHERE a = 1 OR b = 2 LIMIT 5 OFFSET 3",
            "any of:",
        ),
        (
            "SELECT id, v FROM m WHERE a = 1 OR b = 2 ORDER BY v DESC",
            "any of:",
        ),
        ("SELECT DISTINCT c FROM m WHERE a = 1 OR b = 2", "any of:"),
        (
            "SELECT c, count(*), max(v) FROM m WHERE a = 1 OR b = 2 GROUP BY c HAVING count(*) > 8",
            "any of:",
        ),
        (
            "SELECT id FROM m WHERE a = 1 AND b = 2 LIMIT 2 OFFSET 1",
            "all of:",
        ),
        (
            "SELECT id, v FROM m WHERE a = 1 AND b = 2 ORDER BY v DESC",
            "all of:",
        ),
        ("SELECT DISTINCT d FROM m WHERE a = 1 AND b = 2", "all of:"),
        (
            "SELECT d, count(*) FROM m WHERE a = 1 AND b = 2 GROUP BY d",
            "all of:",
        ),
    ] {
        assert!(check(&mut tx, text, &forced, &[has], &[]) > 0, "{text}");
    }
    let parts = |tx: &Tx<Sim>, text: &str| {
        (lines(tx, text, &forced).iter())
            .filter(|l| l.starts_with("index m_"))
            .count()
    };
    for (text, merged, read) in [
        (
            "SELECT id FROM m WHERE a = 1 AND b = 2 AND d = 0",
            Some("all of:"),
            3,
        ),
        (
            "SELECT id FROM m WHERE a = 1 AND b = 2 AND d = 0 AND e = 1",
            Some("all of:"),
            4,
        ),
        (
            "SELECT id FROM m WHERE a = 1 AND b = 2 AND d = 0 AND e = 1 AND c = 1",
            Some("all of:"),
            4,
        ),
        (
            "SELECT id FROM m WHERE a = 1 OR b = 2 OR d = 0 OR e = 3",
            Some("any of:"),
            4,
        ),
        (
            "SELECT id FROM m WHERE a = 1 OR b = 2 OR d = 0 OR e = 3 OR c = 2",
            None,
            0,
        ),
        // `b = 1` is inferred, and is of the family of `a = 1`.
        ("SELECT id FROM m WHERE a = b AND a = 1", None, 1),
        (
            "SELECT id FROM m WHERE a = 1 OR b = (SELECT max(k) FROM j)",
            None,
            0,
        ),
    ] {
        match merged {
            Some(line) => check(&mut tx, text, &forced, &[line], &[]),
            None => check(&mut tx, text, &forced, &[], &["any of:", "all of:"]),
        };
        assert_eq!(parts(&tx, text), read, "{text}");
    }
    // Ids 1 to 8 and the same modulo 10, each once.
    let text = "SELECT id FROM m WHERE (a >= 1 AND a <= 5) OR (a >= 3 AND a <= 8)";
    assert_eq!(check(&mut tx, text, &forced, &["any of:"], &[]), 8 * 40);
    let text = "SELECT v FROM m WHERE a = 1 AND b = 99";
    assert_eq!(check(&mut tx, text, &forced, &["all of:"], &[]), 0);
    assert_eq!(rows_read(&mut tx, text, &forced).1, (0, 0));
}

/// Section 11's writes with a window: the rows of lowest id, as with one index.
#[test]
fn several_indexes_under_a_writes_window() {
    let (_c, _magoi, db) = setup_tables("sql_read_forms_merged_writes");
    let mut tx = db.begin().unwrap();
    several(&mut tx);
    // `a = 1` is ids 1, 11, 21 and on; `b = 2` ids 2, 9, 16 and on.
    for (text, line, left) in [
        (
            "UPDATE m SET v = -1 WHERE a = 1 OR b = 2 LIMIT 2 OFFSET 1",
            "any of:",
            vec![2, 9],
        ),
        (
            "UPDATE m SET v = -2 WHERE a = 1 AND b = 2 LIMIT 1",
            "all of:",
            vec![51],
        ),
    ] {
        let got = lines(&tx, text, &forced());
        assert!(got.iter().any(|l| l == line), "{text}: {got:#?}");
        let plan = plan_with(&tx, text, &forced());
        exec::run(&mut tx, plan).unwrap();
        let set = if line == "any of:" { -1 } else { -2 };
        let rows = query(
            &mut tx,
            &format!("SELECT id FROM m WHERE v = {set} ORDER BY id"),
        );
        let want: Vec<Vec<Value>> = left.into_iter().map(|i| vec![Value::Integer(i)]).collect();
        assert_eq!(rows, want, "{text}");
    }
    let text = "DELETE FROM m WHERE a = 1 OR b = 2 LIMIT 3";
    let got = lines(&tx, text, &forced());
    assert!(got.iter().any(|l| l == "any of:"), "{got:#?}");
    let plan = plan_with(&tx, text, &forced());
    exec::run(&mut tx, plan).unwrap();
    assert_eq!(
        query(
            &mut tx,
            "SELECT min(id), count(*) FROM m WHERE a = 1 OR b = 2"
        ),
        [[Value::Integer(11), Value::Integer(89)]]
    );
}

/// Section 12 under each clause, rows of the columns after the one passed over among them; two
/// columns are not passed over. On trial beside one index whose read costs no less than the
/// scan (gate 2); and where the first column's value is not its entry's (TEXT), a row by id for
/// each value more.
#[test]
fn past_a_first_column_under_each_clause() {
    let (_c, _magoi, db) = setup_tables("sql_read_forms_skips");
    let mut tx = db.begin().unwrap();
    let rows: Vec<String> = (1..=2_000)
        .map(|i| format!("({i}, 's', 0, {}, {}, {})", i % 100, i % 7, i % 2))
        .collect();
    for text in [
        "CREATE TABLE k (id INTEGER PRIMARY KEY, t TEXT, s INTEGER, at INTEGER, z INTEGER, \
         f INTEGER)",
        "CREATE INDEX k_s ON k (s, at, z)",
        "CREATE INDEX k_f ON k (f)",
        "CREATE TABLE x (id INTEGER PRIMARY KEY, t TEXT, s INTEGER, at INTEGER, z INTEGER, \
         f INTEGER)",
        "CREATE INDEX x_t ON x (t, at, z)",
        &format!("INSERT INTO k VALUES {}", rows.join(", ")),
        "INSERT INTO x SELECT * FROM k",
    ] {
        run(&mut tx, text).unwrap_or_else(|e| panic!("{text}: {e:?}"));
    }
    let forced = forced();
    for (text, has) in [
        (
            "SELECT id FROM k WHERE at = 5 LIMIT 3 OFFSET 2",
            "past s: at = 5",
        ),
        (
            "SELECT id, z FROM k WHERE at = 5 ORDER BY z DESC, id",
            "past s: at = 5",
        ),
        ("SELECT DISTINCT z FROM k WHERE at = 5", "past s: at = 5"),
        (
            "SELECT z, count(*), max(id) FROM k WHERE at IN (5, 6) GROUP BY z HAVING count(*) > 5",
            "past s: at",
        ),
        (
            "SELECT id FROM k WHERE (at, z) IN ((20, 3), (21, 4))",
            "past s: ",
        ),
        (
            "SELECT id FROM k WHERE (at, z) > (97, 2) AND at < 99",
            "past s: ",
        ),
    ] {
        assert!(check(&mut tx, text, &forced, &[has], &[]) > 0, "{text}");
    }
    check(
        &mut tx,
        "SELECT id FROM k WHERE z = 3",
        &forced,
        &[],
        &["past "],
    );
    // `id > 5` is guessed to keep so many rows that the key's index costs no less than the
    // scan: the skip is tried.
    let text = "SELECT id FROM k WHERE id > 5 AND at = 5 AND z = 3";
    let trial = ["past s: at = 5 AND z = 3", " values of s, then: a scan"];
    check(&mut tx, text, &Choices::default(), &trial, &[]);
    run(&mut tx, "ANALYZE").unwrap();
    let by_id = crate::sql::plan::choose::by_id(Tuning::ALL, 2_000.0);
    let cost = |text: &str| cost_of(&tx, text, &forced).0;
    let gap = cost("SELECT id FROM x WHERE at = 5") - cost("SELECT id FROM k WHERE at = 5");
    assert!(gap >= by_id, "{gap} {by_id}");
}

/// Section 14 where its rows are kept apart: a `SELECT DISTINCT`, the lowest INTEGER's row read
/// for its value, and a NULL given by the point that asks for it; a made read, whose entries give
/// the column; and a read in an index's order given up after three entries onto its range,
/// passing over them. No row is read but the one whose entry gives no value.
#[test]
fn an_index_alone_under_each_clause() {
    let (_c, _magoi, db) = setup_tables("sql_read_forms_alone");
    let mut tx = db.begin().unwrap();
    alone_table(&mut tx);
    let chosen = Choices::default();
    let from_index = ["rows: a from the index"];
    for (text, read, rows) in [
        ("SELECT DISTINCT a FROM z WHERE a > 1", (0, 0), 3),
        ("SELECT DISTINCT a FROM z WHERE a < 3", (1, 0), 4),
        ("SELECT DISTINCT a FROM z WHERE a IS NULL", (0, 0), 1),
        (
            "SELECT a, count(*) FROM z WHERE a < 3 GROUP BY a + 0",
            (1, 0),
            4,
        ),
    ] {
        assert_eq!(
            check(&mut tx, text, &chosen, &from_index, &[]),
            rows,
            "{text}"
        );
        assert_eq!(rows_read(&mut tx, text, &chosen).1, read, "{text}");
    }
    let text = "SELECT a FROM z WHERE a = (SELECT max(b) FROM z)";
    let has = ["made when the read opens", "rows: a from the index"];
    assert!(check(&mut tx, text, &chosen, &has, &[]) > 0);
    // `b`'s greatest, read by the subquery, walks the 40 rows; its holder reads none.
    assert_eq!(rows_read(&mut tx, text, &chosen).1, (0, 40));
    let by_rule = |carried: bool| Choices {
        tuning: Some(Tuning {
            ordered: false,
            ..Tuning::ALL
        }),
        in_order: Some(InOrder {
            carried,
            margin: false,
            ..InOrder::ALL
        }),
        ..Choices::default()
    };
    // The first rows in order are `a` 1's, which the filter refuses: at a factor of 10 the read
    // gives up after three of the range's 27 entries, which the fallback passes over or reads
    // again.
    let text = "SELECT a FROM z WHERE a > 0 AND a <> 1 ORDER BY a LIMIT 3";
    let got = lines(&tx, text, &by_rule(true));
    for line in ["ids: index order", "rows: a from the index"] {
        assert!(got.iter().any(|l| l == line), "{got:#?}");
    }
    for (carried, entries) in [(true, 27), (false, 30)] {
        let plan = plan_with(&tx, text, &by_rule(carried));
        note::take();
        note::entries();
        let got = exec::run_with(&mut tx, plan, Factor::Fixed(10)).unwrap();
        assert_eq!(
            got.rows(),
            [
                [Value::Integer(2)],
                [Value::Integer(2)],
                [Value::Integer(2)]
            ]
        );
        assert_eq!(note::take(), (0, 0), "carried on {carried}");
        assert_eq!(note::entries(), entries, "carried on {carried}");
    }
}

/// Section 14's order with no `LIMIT` by type: an index read whole alone where every entry gives
/// its column's value or its NULL is told apart (a BOOLEAN's, whose slots' zeros are NULL's
/// alone), and sorted where one could not (a REAL that may be NULL, whose lowest NaN has a slot
/// of zeros too). A BLOB a point fixes is read alone.
#[test]
fn an_index_alone_by_type() {
    let (_c, _magoi, db) = setup_tables("sql_read_forms_alone_types");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE y (id INTEGER PRIMARY KEY, o BOOLEAN, r REAL NOT NULL, q REAL, x BLOB)",
        "CREATE INDEX y_o ON y (o)",
        "CREATE INDEX y_r ON y (r)",
        "CREATE INDEX y_q ON y (q)",
        "CREATE INDEX y_x ON y (x)",
        "INSERT INTO y VALUES (1, TRUE, 1.5, NULL, x'01'), (2, NULL, -0.0, 2.5, x'02'), \
         (3, FALSE, 0.0, -1.0, x'01'), (4, FALSE, -2.0, NULL, NULL), (5, TRUE, 1e300, 0.0, x'')",
    ] {
        run(&mut tx, text).unwrap_or_else(|e| panic!("{text}: {e:?}"));
    }
    let chosen = Choices::default();
    for (text, has, lacks) in [
        ("SELECT o FROM y ORDER BY o", "ids: index order", "sort"),
        (
            "SELECT o FROM y ORDER BY o DESC",
            "ids: reverse index order",
            "sort",
        ),
        ("SELECT r FROM y ORDER BY r", "ids: index order", "sort"),
        ("SELECT q FROM y ORDER BY q", "sort q", "ids: index order"),
        (
            "SELECT x FROM y WHERE x = x'01'",
            "rows: x from the index",
            "columns:",
        ),
    ] {
        assert!(
            check(&mut tx, text, &chosen, &[has], &[lacks]) > 1,
            "{text}"
        );
    }
}

/// Section 9 at its edges: a `count` of a column with no NULL the length or the ranges of an
/// index, one of a column with NULLs over several ranges; an end whose entry gives no value (the
/// lowest INTEGER, the lowest NaN) reading its row; and what is not answered from an index.
#[test]
fn what_an_index_answers_of_an_aggregate() {
    let (_c, _magoi, db) = setup_tables("sql_read_forms_answered");
    let mut tx = db.begin().unwrap();
    alone_table(&mut tx);
    for text in [
        "CREATE TABLE e (id INTEGER PRIMARY KEY, c INTEGER, a INTEGER, r REAL)",
        "CREATE INDEX e_ca ON e (c, a)",
        "CREATE INDEX e_r ON e (r)",
    ] {
        run(&mut tx, text).unwrap();
    }
    let e = tx.table("e").unwrap().unwrap();
    let (int, real) = (Value::Integer, Value::Real);
    // The NaN first in the REAL order.
    let lowest = f64::from_bits(u64::MAX);
    for row in [
        [int(1), int(1), int(5), real(1.0)],
        [int(2), int(1), Value::Null, real(lowest)],
        [int(3), int(2), int(6), Value::Null],
        [int(4), int(2), int(7), real(f64::NEG_INFINITY)],
        [int(5), int(3), int(8), real(f64::NAN)],
    ] {
        tx.insert(&e, &row).unwrap();
    }
    let forced = forced();
    for (text, has, want, read) in [
        (
            "SELECT count(b) FROM z",
            "count(b) from: the length of index z_pkey",
            int(40),
            0,
        ),
        (
            "SELECT count(b) FROM z WHERE a = 1",
            "count(b) from: index z_a: a = 1",
            int(7),
            0,
        ),
        (
            "SELECT count(b) FROM z WHERE a IN (1, 2)",
            "count(b) from: index z_a",
            int(13),
            0,
        ),
        (
            "SELECT count(a) FROM e WHERE c IN (1, 2)",
            "count(a) from: index e_ca",
            int(3),
            0,
        ),
        (
            "SELECT min(a) FROM z",
            "min(a) from: the first of index z_a",
            int(i64::MIN),
            1,
        ),
        (
            "SELECT min(r) FROM e",
            "min(r) from: the first of index e_r",
            real(lowest),
            1,
        ),
        (
            "SELECT max(r) FROM e",
            "max(r) from: the last of index e_r",
            real(f64::NAN),
            0,
        ),
    ] {
        check(&mut tx, text, &forced, &[has], &[]);
        assert_eq!(query(&mut tx, text), [[want]], "{text}");
        assert_eq!(rows_read(&mut tx, text, &forced).1, (read, 0), "{text}");
    }
    for text in [
        "SELECT min(m COLLATE binary) FROM z",
        "SELECT min(DISTINCT a) FROM z",
        "SELECT count(DISTINCT a) FROM z",
        "SELECT max(a) FROM z HAVING b >= 0",
        "SELECT min(a), max(a), n FROM z",
        "SELECT count(*) FROM z WHERE a = 1 AND n <> 'n1'",
    ] {
        check(&mut tx, text, &forced, &[], &[" from: "]);
    }
    // A filter left: an end is read past the rows it refuses, but where the order of the block's
    // rows decides a value of what holds it.
    let end = "SELECT max(a) AS k, id AS x FROM z WHERE n <> 'n1'";
    check(
        &mut tx,
        end,
        &forced,
        &["max(a) from: the last of index z_a"],
        &[],
    );
    let held = format!("SELECT k, x FROM ({end}) d GROUP BY k");
    check(&mut tx, &held, &forced, &[], &[" from: "]);
}

/// Section 10 at its edges: read backwards under a `LIMIT`, a `HAVING` that fails at a group past
/// the window still fails; a `SELECT DISTINCT` over the groups reads past the window's number
/// of them; an index of the `WHERE`'s point alone gives way to one that holds the keys after it;
/// and a hop that reads no row under a `HAVING`.
#[test]
fn groups_by_hops_at_the_edges() {
    let (_c, _magoi, db) = setup_tables("sql_read_forms_hops");
    let mut tx = db.begin().unwrap();
    alone_table(&mut tx);
    let forced = forced();
    let text = "SELECT a, count(*) FROM z GROUP BY a HAVING 10 / a > 0 ORDER BY a DESC LIMIT 1";
    let got = lines(&tx, text, &forced);
    assert!(
        got.iter()
            .any(|l| l == "group by a, last first, by hops of index z_a"),
        "{got:#?}"
    );
    let want = rows_read(&mut tx, text, &reference()).0;
    assert!(
        want.as_ref().is_err_and(|e| e.contains("division by zero")),
        "{want:?}"
    );
    assert_eq!(rows_read(&mut tx, text, &forced).0, want);
    // Every group is read for a `HAVING` that could fail, those of NULL and of the lowest INTEGER
    // by their rows, and the window's alone for one that cannot.
    for (having, read) in [("a + 0 > 0", 2), ("count(*) > 5", 0)] {
        let text =
            format!("SELECT a, count(*) FROM z GROUP BY a HAVING {having} ORDER BY a DESC LIMIT 1");
        let has = ["group by a, last first, by hops of index z_a"];
        assert_eq!(check(&mut tx, &text, &forced, &has, &[]), 1, "{text}");
        assert_eq!(rows_read(&mut tx, &text, &forced).1, (read, 0), "{text}");
    }
    // The counts of `a`'s groups, in order: 4 NULLs, 1 of the lowest INTEGER, 8 of 0, then 7, 6,
    // 7 and 7: the second distinct row is the third group's.
    let text = "SELECT DISTINCT count(*) > 6 FROM z GROUP BY a LIMIT 2";
    let hopped = ["by hops of index z_a"];
    assert_eq!(check(&mut tx, text, &forced, &hopped, &[]), 2);
    let text = "SELECT b, count(*) FROM z WHERE a = 1 GROUP BY b";
    assert_eq!(
        check(&mut tx, text, &forced, &["by hops of index z_ab"], &[]),
        3
    );
    let text = "SELECT a, max(b) FROM z GROUP BY a";
    assert_eq!(
        check(&mut tx, text, &forced, &["by hops of index z_ab"], &[]),
        7
    );
    let text = "SELECT a, count(*) FROM z GROUP BY a HAVING count(*) > 5";
    assert_eq!(
        check(&mut tx, text, &forced, &["by hops of index z_a"], &[]),
        5
    );
    let plan = plan_with(&tx, text, &forced);
    let Node::Query {
        group: Some(group), ..
    } = &plan.0
    else {
        panic!("{plan:?}");
    };
    assert!(
        group.hops.as_ref().is_some_and(|h| h.keyed_alone),
        "{plan:?}"
    );
    // The NULLs' and the lowest INTEGER's hops read their rows.
    assert_eq!(rows_read(&mut tx, text, &forced).1, (2, 0));
}

/// Section 9's edges of a quantified comparison at their edges: `= ALL` and `<> ANY`, decided by
/// the least and the greatest alone, over one value, several, a NULL among them, NULLs alone and no row; an INTEGER against
/// an indexed REAL and the other way round, the zeros apart; after two points of one index; a BLOB
/// and a BOOLEAN; and not in a collation other than the column's.
#[test]
fn edges_of_each_kind() {
    let (_c, _magoi, db) = setup_tables("sql_read_forms_edges");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE e (id INTEGER PRIMARY KEY, g INTEGER, h INTEGER, k INTEGER, r REAL, \
         n TEXT COLLATE nocase, o BOOLEAN, x BLOB)",
        "CREATE INDEX e_ghk ON e (g, h, k)",
        "CREATE INDEX e_r ON e (r)",
        "CREATE INDEX e_k ON e (k)",
        "CREATE INDEX e_n ON e (n)",
        "CREATE INDEX e_o ON e (o)",
        "CREATE INDEX e_x ON e (x)",
        "INSERT INTO e VALUES (1, 1, 1, 5, -0.0, 'B', TRUE, x'01'), \
         (2, 1, 1, 5, 0.0, 'b', TRUE, x'0102'), (3, 1, 2, 2, 4.5, 'c', FALSE, x'02'), \
         (4, 1, 2, 7, 5.0, 'C', TRUE, x'01'), (5, 2, 1, NULL, 1.0, 'd', NULL, NULL), \
         (6, 2, 1, 5, 2.0, NULL, TRUE, x'ff'), (7, 3, 1, NULL, NULL, NULL, NULL, NULL), \
         (8, 3, 1, NULL, NULL, NULL, NULL, NULL)",
        "CREATE TABLE z (id INTEGER PRIMARY KEY, v INTEGER, r REAL, s TEXT, o BOOLEAN, x BLOB)",
        "INSERT INTO z VALUES (1, 5, -0.0, 'B', TRUE, x'01'), (2, 0, 0.0, 'b', FALSE, x'ff'), \
         (3, NULL, NULL, NULL, NULL, NULL), (4, 9, 5.0, 'a', TRUE, x''), (5, 2, 7.5, 'D', TRUE, x'02')",
    ] {
        run(&mut tx, text).unwrap_or_else(|e| panic!("{text}: {e:?}"));
    }
    let chosen = Choices::default();
    let from = "its edges from: index ";
    for form in ["= ALL", "<> ANY", "< ALL", ">= ANY"] {
        for (value, of, index) in [
            (
                "v",
                "SELECT k FROM e WHERE g = 1 AND h = 1",
                "e_ghk: g = 1 AND h = 1",
            ),
            (
                "v",
                "SELECT k FROM e WHERE g = 1 AND h = 2",
                "e_ghk: g = 1 AND h = 2",
            ),
            (
                "v",
                "SELECT k FROM e WHERE g = 2 AND h = 1",
                "e_ghk: g = 2 AND h = 1",
            ),
            (
                "v",
                "SELECT k FROM e WHERE g = 3 AND h = 1",
                "e_ghk: g = 3 AND h = 1",
            ),
            (
                "v",
                "SELECT k FROM e WHERE g = 9 AND h = 9",
                "e_ghk: g = 9 AND h = 9",
            ),
            // An INTEGER against REALs, and a REAL against INTEGERs.
            ("v", "SELECT r FROM e", "e_r"),
            ("r", "SELECT k FROM e", "e_k"),
            ("r", "SELECT r FROM e", "e_r"),
            ("s", "SELECT n FROM e", "e_n"),
            ("o", "SELECT o FROM e", "e_o"),
            ("x", "SELECT x FROM e", "e_x"),
        ] {
            let text = match value {
                "s" => format!("SELECT id, s COLLATE nocase {form} ({of}) FROM z"),
                _ => format!("SELECT id, {value} {form} ({of}) FROM z"),
            };
            check(&mut tx, &text, &chosen, &[&format!("{from}{index}")], &[]);
        }
        // `'B'` and `'b'` are two in `binary`, which `e_n` does not tell apart.
        let text = format!("SELECT id, s COLLATE binary {form} (SELECT n FROM e) FROM z");
        check(&mut tx, &text, &chosen, &[], &[from]);
    }
    // By hand: 5 is the one value of `g` 1 and `h` 1; `0` is `0.0` and not `-0.0`.
    let text = "SELECT v = ALL (SELECT k FROM e WHERE g = 1 AND h = 1), \
                v <> ANY (SELECT r FROM e WHERE r < 0.5), v = ALL (SELECT k FROM e WHERE g = 9) \
                FROM z WHERE id < 4 ORDER BY id";
    let (yes, no) = (Value::Boolean(true), Value::Boolean(false));
    assert_eq!(
        query(&mut tx, text),
        [
            [yes.clone(), yes.clone(), yes.clone()],
            [no, yes.clone(), yes.clone()],
            [Value::Null, Value::Null, yes],
        ]
    );
}
