//! How a join reads a later table, at the edges of each read of `docs/sql-new-reads-plan.md`:
//! a value known from the outer row that cannot fail, one that can before another column of its
//! index, and a `LIKE`'s stem with an escape (section 5); lookups kept, past each bound of what
//! is kept (section 6); lookups batched before and behind other steps, and inside an outer join
//! (section 7); and a held table's key whose value fails, finds nothing or is a subquery's
//! (section 4). `new_reads` holds each read's plain cases. Every statement gives the reference's
//! rows, in order, or its error.

use super::new_reads::{batched, lines, lookups, reference, rows_read, shop};
use super::support::{Sim, run, setup_tables};
use crate::model::tables::{Tx, Value};
use crate::sql::exec::{self, Factor, note};
use crate::sql::plan::{Choices, NewReads};
use crate::sql::{self, Params};

/// Runs each of `texts` in `tx`.
fn make(tx: &mut Tx<Sim>, texts: &[&str]) {
    for text in texts {
        run(tx, text).unwrap_or_else(|e| panic!("{text}: {e:?}"));
    }
}

/// `text`'s plan under `choices` has each line of `has` and none that holds one of `lacks`, and
/// gives what the reference gives: how many rows, or `None` for its error.
#[track_caller]
fn check(
    tx: &mut Tx<Sim>,
    text: &str,
    choices: &Choices,
    has: &[&str],
    lacks: &[&str],
) -> Option<usize> {
    let got = lines(tx, text, choices);
    for line in has {
        assert!(got.iter().any(|l| l == line), "{text}\nno {line}: {got:#?}");
    }
    for part in lacks {
        assert!(
            !got.iter().any(|l| l.contains(part)),
            "{text}\na {part}: {got:#?}"
        );
    }
    let want = rows_read(tx, text, &reference()).0;
    assert_eq!(rows_read(tx, text, choices).0, want, "{text}");
    want.ok().map(|rows| rows.len())
}

/// Every new read, taken wherever it applies; lookups wherever an index answers.
fn kept() -> Choices {
    lookups(NewReads {
        margin: false,
        ..NewReads::ALL
    })
}

/// A value that cannot fail leaves the filter: nothing is left to try of the row, and the outer
/// column it reads, named nowhere else, is read all the same. A value that can fail stays, and so
/// does every column of the index after it, since the walk may drop it.
#[test]
fn a_value_that_leaves_the_filter_and_one_that_stays() {
    let (_c, _magoi, db) = setup_tables("sql_join_reads_values");
    let mut tx = db.begin().unwrap();
    make(
        &mut tx,
        &[
            "CREATE TABLE p (id INTEGER PRIMARY KEY, x INTEGER, y INTEGER)",
            "INSERT INTO p VALUES (1, 5, 1), (2, -5, 2), (3, NULL, 1), (4, 0, 9)",
            "CREATE TABLE q (id INTEGER PRIMARY KEY, flag BOOLEAN, a INTEGER, b INTEGER)",
            "CREATE INDEX q_flag ON q (flag)",
            "CREATE INDEX q_ab ON q (a, b)",
            "INSERT INTO q VALUES (1, TRUE, 6, 1), (2, FALSE, -4, 2), (3, NULL, 6, 2), \
             (4, TRUE, 1, 9), (5, FALSE, 6, 1)",
        ],
    );
    let all = lookups(NewReads::ALL);
    for (value, rows) in [("p.x > 0", 6), ("p.x IS NOT NULL", 8), ("p.x IN (5, 0)", 6)] {
        let text = format!("SELECT p.id, q.id FROM p JOIN q ON q.flag = ({value})");
        let got = lines(&tx, &text, &all);
        let read = "index q_flag, for each outer row: flag = ";
        assert!(got.iter().any(|l| l.starts_with(read)), "{got:#?}");
        // `p`'s `x` is read for the value alone.
        let lacks = ["joining: ", "filter: "];
        let found = check(&mut tx, &text, &all, &["columns: id, x"], &lacks);
        assert_eq!(found, Some(rows), "{text}");
    }
    // `q.a = p.x + 1`, which can fail, evaluated after `q.b = p.y`, its value too
    // (`docs/sql-filter-order-plan.md`): as written the other way round, below.
    let text = "SELECT p.id, q.id FROM p JOIN q ON q.a = p.x + 1 AND q.b = p.y";
    let read = "index q_ab, for each outer row: b = p.y AND a = p.x + 1";
    let joining = "joining: q.b = p.y AND q.a = p.x + 1";
    assert_eq!(check(&mut tx, text, &all, &[read, joining], &[]), Some(4));
    // The fifth row's `x + 1` overflows: its lookup is a scan, whose every row is refused by `b`
    // before `a` is reached. Were `b` taken as answered, the statement would fail.
    run(&mut tx, "INSERT INTO p VALUES (5, 9223372036854775807, 7)").unwrap();
    let text = "SELECT p.id, q.id FROM p JOIN q ON q.b = p.y AND q.a = p.x + 1";
    let has = [
        "index q_ab, for each outer row: b = p.y AND a = p.x + 1",
        "joining: q.b = p.y AND q.a = p.x + 1",
    ];
    assert_eq!(check(&mut tx, text, &all, &has, &[]), Some(4));
    run(&mut tx, "UPDATE q SET b = 7 WHERE id = 2").unwrap();
    assert_eq!(check(&mut tx, text, &all, &has, &[]), None);
}

/// A `LIKE`'s stem made from the outer row's pattern, read with its constant escape; a pattern
/// that ends in its escape is a scan, which fails where the table has a row; a NULL one reads
/// nothing; and an escape of the outer row's is no lookup.
#[test]
fn a_stem_with_an_escape() {
    let (_c, _magoi, db) = setup_tables("sql_join_reads_stems");
    let mut tx = db.begin().unwrap();
    make(
        &mut tx,
        &[
            "CREATE TABLE p (id INTEGER PRIMARY KEY, pat TEXT, esc TEXT)",
            "INSERT INTO p VALUES (1, 'a!%b%', '!'), (2, 'ab%', '!'), (3, NULL, '!'), \
             (4, '%b', '!')",
            "CREATE TABLE q (id INTEGER PRIMARY KEY, s TEXT)",
            "CREATE INDEX q_s ON q (s)",
            "INSERT INTO q VALUES (1, 'a%bc'), (2, 'abc'), (3, 'ab'), (4, 'x'), (5, NULL)",
            "CREATE TABLE e (id INTEGER PRIMARY KEY, s TEXT)",
            "CREATE INDEX e_s ON e (s)",
        ],
    );
    let all = lookups(NewReads::ALL);
    let text = "SELECT p.id, q.id FROM p JOIN q ON q.s LIKE p.pat ESCAPE '!'";
    let read = "index q_s, for each outer row: s LIKE p.pat ESCAPE '!'";
    assert_eq!(check(&mut tx, text, &all, &[read], &[]), Some(4));
    // The NULL pattern reads no row of `q`, whose rows are read by id.
    let null = format!("{text} WHERE p.id = 3");
    assert_eq!(check(&mut tx, &null, &all, &[read], &[]), Some(0));
    assert_eq!(rows_read(&mut tx, &null, &all).1, (1, 0));
    let other = "SELECT p.id, q.id FROM p JOIN q ON q.s LIKE p.pat ESCAPE p.esc";
    assert_eq!(
        check(&mut tx, other, &all, &[], &["for each outer row"]),
        Some(4)
    );
    run(&mut tx, "INSERT INTO p VALUES (5, 'ab!', '!')").unwrap();
    assert_eq!(check(&mut tx, text, &all, &[read], &[]), None);
    let empty = "SELECT p.id, e.id FROM p JOIN e ON e.s LIKE p.pat ESCAPE '!'";
    let read = "index e_s, for each outer row: s LIKE p.pat ESCAPE '!'";
    assert_eq!(check(&mut tx, empty, &all, &[read], &[]), Some(0));
}

/// What is kept of a step's lookups: `KEPT_LOOKUPS` values and no more, the rest by the last key
/// alone; not a key past `KEPT_BYTES`; not past the bytes the join may hold; the values that find
/// no row, a NULL's among them; and a row kept is tried again by what joins it to each outer row.
#[test]
fn what_is_kept_of_the_lookups() {
    use crate::sql::plan::choose::KEPT_LOOKUPS;
    let (_c, _magoi, db) = setup_tables("sql_join_reads_kept");
    let mut tx = db.begin().unwrap();
    let many = KEPT_LOOKUPS as i64 + 20;
    let values =
        |of: &dyn Fn(i64) -> String, n: i64| (1..=n).map(of).collect::<Vec<String>>().join(", ");
    make(
        &mut tx,
        &[
            "CREATE TABLE u (id INTEGER PRIMARY KEY, name TEXT)",
            &format!(
                "INSERT INTO u VALUES {}",
                values(&|i| format!("({i}, 'n{i}')"), many)
            ),
            "CREATE TABLE o (id INTEGER PRIMARY KEY, user_id INTEGER, t TEXT)",
            // Each value twice, the second time after every other.
            &format!(
                "INSERT INTO o VALUES {}",
                values(&|i| format!("({i}, {}, 'x')", (i - 1) % many + 1), 2 * many)
            ),
            // A value past the cap twice running: the second time the last key's.
            &format!(
                "INSERT INTO o VALUES ({}, {past}, 'x'), ({}, {past}, 'x')",
                2 * many + 1,
                2 * many + 2,
                past = many - 5
            ),
        ],
    );
    let text = "SELECT o.id, u.name FROM o JOIN u ON u.id = o.user_id";
    note::kept_lookups();
    let (rows, (by_id, _)) = rows_read(&mut tx, text, &kept());
    assert_eq!(rows.unwrap().len() as i64, 2 * many + 2);
    assert_eq!(note::kept_lookups(), KEPT_LOOKUPS as u64 + 1);
    assert_eq!(by_id as i64, 2 * many + 2 - (KEPT_LOOKUPS as i64 + 1));

    let long = format!("'{}'", "k".repeat(1_100));
    make(
        &mut tx,
        &[
            "CREATE TABLE s (id INTEGER PRIMARY KEY, t TEXT, n INTEGER)",
            "CREATE INDEX s_t ON s (t)",
            &format!("INSERT INTO s VALUES (1, 'a', 1), (2, 'a', 9), (3, {long}, 1), (4, 'b', 5)"),
            "CREATE TABLE p (id INTEGER PRIMARY KEY, t TEXT, n INTEGER)",
            &format!(
                "INSERT INTO p VALUES (1, 'a', 0), (2, NULL, 0), (3, 'none', 0), (4, 'a', 5), \
                 (5, NULL, 0), (6, 'none', 0), (7, {long}, 0), (8, 'b', 0), (9, {long}, 0)"
            ),
        ],
    );
    let left = "SELECT p.id, s.id FROM p LEFT JOIN s ON s.t = p.t AND s.n > p.n AND s.n < 9";
    let has = ["kept by: p.t"];
    assert_eq!(check(&mut tx, left, &kept(), &has, &[]), Some(9));
    note::kept_lookups();
    rows_read(&mut tx, left, &kept()).0.unwrap();
    // The second of `'a'`, whose row kept joins it no more, of NULL and of `'none'`; neither of
    // the long value's.
    assert_eq!(note::kept_lookups(), 3);
    // Past the bytes the join may hold, a value's rows are dropped and read again. A row of `s`
    // is held as its `id` alone, and `'a'` has two: where one fits, its bytes are given back, and
    // the one row of `'b'` takes them; where two do, `'a'` is kept and `'b'` does not fit.
    make(
        &mut tx,
        &[
            "CREATE TABLE v (id INTEGER PRIMARY KEY, t TEXT)",
            "INSERT INTO v VALUES (1, 'a'), (2, 'b'), (3, 'b'), (4, 'a')",
        ],
    );
    let text = "SELECT v.id, s.id FROM v JOIN s ON s.t = v.t";
    assert_eq!(
        check(&mut tx, text, &kept(), &["columns: id"], &[]),
        Some(6)
    );
    let want = rows_read(&mut tx, text, &reference()).0.unwrap();
    let row = std::mem::size_of::<Value>() as u64;
    for (held, hits, read) in [(0, 0, 6), (row, 1, 5), (2 * row, 1, 4), (3 * row, 2, 3)] {
        let prepared = sql::prepare(text).unwrap();
        let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &kept()).unwrap();
        note::kept_lookups();
        note::take();
        let got = exec::run_held(&mut tx, plan, Factor::Fixed(0), held).unwrap();
        assert_eq!(got.rows(), &want[..], "{held} bytes");
        assert_eq!(note::kept_lookups(), hits, "{held} bytes");
        assert_eq!(note::take().0, read, "{held} bytes");
    }
}

/// A batch before a lookup and before an outer join's, and behind a held table; inside a `RIGHT`
/// join whose group is the one table, not the two; an outer row of a NULL key, one whose ranges
/// come to a scan not held, and the first error in the order of the outer rows.
#[test]
fn batches_beside_other_steps() {
    let (_c, _magoi, mut tx) = shop("sql_join_reads_batches");
    make(
        &mut tx,
        &[
            "CREATE TABLE x (id INTEGER PRIMARY KEY, k INTEGER)",
            "INSERT INTO x VALUES (1, 1), (2, 2), (3, 2)",
            "UPDATE o SET user_id = NULL WHERE mod(id, 7) = 0",
        ],
    );
    let on = batched(true);
    for (text, batch) in [
        (
            "SELECT o.id, u.name, x.id FROM o JOIN u ON u.id = o.user_id JOIN x ON x.id = u.k",
            true,
        ),
        (
            "SELECT o.id, u.name, x.id FROM o JOIN u ON u.id = o.user_id LEFT JOIN x ON x.id = u.k",
            true,
        ),
        (
            "SELECT o.id, u.name, x.id FROM o LEFT JOIN u ON u.id = o.user_id \
             LEFT JOIN x ON x.k = u.k AND x.id > 1",
            true,
        ),
        (
            "SELECT o.id, x.id, u.name FROM o JOIN x ON x.k + 0 = o.id JOIN u ON u.id = o.user_id",
            true,
        ),
        // 500 rows reach the third table: the first two batches fill with rows of `x` still to
        // come for the order in hand.
        (
            "SELECT o.id, x.id, u.name FROM o JOIN x ON x.k + 0 > mod(o.id, 3) \
             JOIN u ON u.id = o.user_id",
            true,
        ),
        (
            "SELECT o.id, u.name FROM u RIGHT JOIN o ON u.id = o.user_id",
            true,
        ),
        (
            "SELECT o.id, u.name, x.id FROM x JOIN u ON x.k = u.k RIGHT JOIN o ON u.id = o.user_id",
            false,
        ),
        (
            "SELECT o.id, u.name, x.id FROM u JOIN x ON x.k = u.k RIGHT JOIN o ON u.id = o.user_id",
            false,
        ),
    ] {
        let got = lines(&tx, text, &on);
        assert_eq!(
            got.iter().any(|l| l == "batched"),
            batch,
            "{text}: {got:#?}"
        );
        assert!(check(&mut tx, text, &on, &[], &[]).unwrap() > 1, "{text}");
    }
    // Its estimate, under the line that says it is batched: a row for each of 300 orders, the
    // lengths given, since the loops given alone are not estimated.
    let estimated = Choices {
        lengths: Some(vec![300, crate::sql::plan::choose::BATCH_LENGTH]),
        ..lookups(NewReads {
            kept: false,
            ..NewReads::ALL
        })
    };
    let text = "ESTIMATE SELECT o.id, u.name FROM o JOIN u ON u.id = o.user_id";
    let got = lines(&tx, text, &estimated);
    let at = got.iter().position(|l| l == "batched").expect("batched");
    let estimate = "estimate: for 300 outer rows, 1 rows read each (unique), ";
    assert!(
        got[at..].iter().any(|l| l.starts_with(estimate)),
        "{got:#?}"
    );
    // One order fails in the lookup's value and the fifth in the `ON`'s conjunct of `o` alone:
    // the error is the first order's, whichever that is.
    for (value, own) in [("3", "5"), ("8", "5")] {
        let text = format!(
            "SELECT o.id, u.name FROM o LEFT JOIN u ON u.id = 150 / ({value} - o.id) \
             AND 10 / ({own} - o.id) <> 99"
        );
        assert_eq!(
            check(&mut tx, &text, &on, &["batched"], &[]),
            None,
            "{text}"
        );
    }
    // One fails as `o` is read, ahead of the batch, and one in the `ON` as the batch is made: the
    // error is again the first order's.
    for (read, own) in [("8", "5"), ("5", "8")] {
        let text = format!(
            "SELECT o.id, u.name FROM o LEFT JOIN u ON u.id = o.user_id \
             AND 10 / ({own} - o.id) <> 99 WHERE 10 / ({read} - o.id) <> 99"
        );
        let found = check(&mut tx, &text, &on, &["batched"], &[]);
        assert_eq!(found, None, "{text}");
    }
    let unheld = lookups(NewReads {
        margin: false,
        kept: false,
        hold_scan: false,
        ..NewReads::ALL
    });
    for end in ["", " WHERE o.id <> 6"] {
        let text = format!("SELECT o.id, u.name FROM o JOIN u ON u.id = 150 / (6 - o.id){end}");
        let found = check(&mut tx, &text, &unheld, &["batched"], &[]);
        assert_eq!(found.is_some(), !end.is_empty(), "{text}");
    }
}

/// A held table's key: a value that fails tries every held row, so that it fails where there is
/// one and where what stands before it in the `ON` is not FALSE; a key of NULLs alone matches
/// nothing; and a correlated subquery's value is found as another is.
#[test]
fn a_held_tables_key_at_its_edges() {
    let (_c, _magoi, db) = setup_tables("sql_join_reads_keyed");
    let mut tx = db.begin().unwrap();
    make(
        &mut tx,
        &[
            "CREATE TABLE p (id INTEGER PRIMARY KEY, k INTEGER, g INTEGER)",
            "INSERT INTO p VALUES (1, 5, 1), (2, 0, 2), (3, 2, 1), (4, NULL, 1)",
            "CREATE TABLE q (id INTEGER PRIMARY KEY, k INTEGER, g INTEGER)",
            "INSERT INTO q VALUES (1, 2, 1), (2, 5, 1), (3, 5, 3), (4, NULL, 1)",
            "CREATE TABLE e (id INTEGER PRIMARY KEY, k INTEGER, g INTEGER)",
            "CREATE TABLE n (id INTEGER PRIMARY KEY, k INTEGER, g INTEGER)",
            "INSERT INTO n VALUES (1, NULL, 1), (2, NULL, 1)",
        ],
    );
    // Held and keyed: no index on `k`.
    let keyed = kept();
    let join = |table: &str, on: &str| format!("SELECT p.id, t.id FROM p JOIN {table} t ON {on}");
    let key = ["keyed by: t.k = 10 / p.k"];
    for (table, on, found) in [
        ("q", "t.k = 10 / p.k", None),
        ("e", "t.k = 10 / p.k", Some(0)),
        ("n", "t.k = 10 / p.k", None),
    ] {
        assert_eq!(
            check(&mut tx, &join(table, on), &keyed, &key, &[]),
            found,
            "{table}"
        );
    }
    // `p`'s second row, whose `g` is no `q`'s, fails nowhere.
    let guarded = join("q", "t.g = p.g AND t.k = 10 / p.k");
    let key = ["keyed by: t.g = p.g AND t.k = 10 / p.k"];
    assert_eq!(check(&mut tx, &guarded, &keyed, &key, &[]), Some(2));
    let nulls = join("n", "t.k = p.k");
    assert_eq!(
        check(&mut tx, &nulls, &keyed, &["keyed by: t.k = p.k"], &[]),
        Some(0)
    );
    let subquery = join("q", "t.k = (SELECT max(x.k) FROM q x WHERE x.g = p.g)");
    let key = ["keyed by: t.k = (subquery 0)"];
    assert_eq!(check(&mut tx, &subquery, &keyed, &key, &[]), Some(6));
    let rows = rows_read(&mut tx, &subquery, &keyed).0.unwrap();
    assert_eq!(rows[0], [Value::Integer(1), Value::Integer(2)]);
}

/// What a lookup is kept by, as `EXPLAIN` writes it: every outer column and expression its values
/// read, in the index's order; a `BETWEEN`'s two, an `IN`'s each, a `LIKE`'s pattern; nothing of a
/// constant. And bounds of two types, each compared as it is.
#[test]
fn what_a_lookup_is_kept_by() {
    let (_c, _magoi, db) = setup_tables("sql_join_reads_kept_by");
    let mut tx = db.begin().unwrap();
    make(
        &mut tx,
        &[
            "CREATE TABLE p (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, r REAL, s TEXT)",
            "INSERT INTO p VALUES (1, 1, 2, 2.5, 'x'), (2, 1, 2, 2.5, 'x'), (3, 2, 3, 9.0, 'y')",
            "CREATE TABLE q (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, s TEXT)",
            "CREATE INDEX q_ab ON q (a, b)",
            "CREATE INDEX q_s ON q (s)",
            "INSERT INTO q VALUES (1, 1, 2, 'x1'), (2, 1, 3, 'x2'), (3, 2, 2, 'y'), (4, 2, 4, 'yy')",
        ],
    );
    for (on, by, rows) in [
        ("q.a = p.a AND q.b = p.b", "p.a, p.b", 2),
        ("q.a = 2 AND q.b = p.b + 1", "p.b + 1", 1),
        ("q.a = p.a AND q.b BETWEEN p.a AND p.b", "p.a, p.a, p.b", 3),
        ("q.a = p.a AND q.b BETWEEN p.a AND p.r", "p.a, p.a, p.r", 4),
        ("q.a IN (p.a, p.b, 9)", "p.a, p.b", 10),
        ("q.s LIKE concat(p.s, '%')", "concat(p.s, '%')", 6),
    ] {
        let text = format!("SELECT p.id, q.id FROM p JOIN q ON {on}");
        let line = format!("kept by: {by}");
        assert_eq!(
            check(&mut tx, &text, &kept(), &[&line], &[]),
            Some(rows),
            "{on}"
        );
        note::kept_lookups();
        rows_read(&mut tx, &text, &kept()).0.unwrap();
        assert!(note::kept_lookups() > 0, "{on}");
    }
}
