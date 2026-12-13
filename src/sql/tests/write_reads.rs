//! How an `UPDATE` and a `DELETE` read their rows where a query's read of the same form is
//! tested elsewhere (`in_order`, `new_reads`, `sub_picking`): through an index that holds the
//! first keys (`docs/sql-ordered-reads-plan.md`, section 8), through one given up and carried
//! on with rows already taken (section 10), through a made read in its index's order (section
//! 9), and an `UPDATE` through an index alone (`docs/sql-new-reads-plan.md`, section 14). Each
//! write's rows are those the plan with every section off writes.

use super::new_reads::lines;
use super::support::{Sim, check_text, plan_with, query, run, setup_tables};
use crate::model::tables::{Db, Value};
use crate::sql::exec::{self, Factor, note};
use crate::sql::plan::{Choices, InOrder, NewReads, Tuning};

/// `big` of 400 rows, analysed: `a` in runs of 4 ids, `b` no two alike in a run, `c` the id
/// modulo 5; an index on `a`. `few` holds three of `a`'s values. Committed.
fn tables(name: &str) -> (impl Sized, impl Sized, Db<Sim>) {
    let (c, engine, db) = setup_tables(name);
    let mut tx = db.begin().unwrap();
    let rows: Vec<String> = (1..=400)
        .map(|i| format!("({i}, {}, {}, {})", (i - 1) / 4, i * 7 % 13, i % 5))
        .collect();
    for text in [
        "CREATE TABLE big (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, c INTEGER, \
         note TEXT)"
            .to_string(),
        "CREATE INDEX big_a ON big (a)".to_string(),
        format!("INSERT INTO big (id, a, b, c) VALUES {}", rows.join(", ")),
        "CREATE TABLE few (x INTEGER)".to_string(),
        "INSERT INTO few VALUES (3), (50), (7)".to_string(),
        "ANALYZE".to_string(),
    ] {
        run(&mut tx, &text).unwrap_or_else(|e| panic!("{text}: {e:?}"));
    }
    tx.commit().unwrap();
    (c, engine, db)
}

/// Every read in an index's order taken where it applies, nothing weighed; carrying on where
/// `carried`.
fn ordered(carried: bool) -> Choices {
    Choices {
        in_order: Some(InOrder {
            carried,
            margin: false,
            ..InOrder::ALL
        }),
        ..Choices::default()
    }
}

/// No read in an index's order but by the rule's, as before the plans.
fn sorted() -> Choices {
    Choices {
        tuning: Some(Tuning::NONE),
        in_order: Some(InOrder::NONE),
        new_reads: Some(NewReads::NONE),
        ..Choices::default()
    }
}

/// [`ordered`], a range's read in order the rule's, as before the heuristics plan's margin.
fn by_rule(carried: bool) -> Choices {
    Choices {
        tuning: Some(Tuning {
            ordered: false,
            ..Tuning::ALL
        }),
        ..ordered(carried)
    }
}

/// The ids of the rows `write` writes, planned by `choices` and run at `factor` in a
/// transaction of its own, dropped; and the rows it read by id and walked. A row is written
/// where it is gone or its `note` is set.
fn written(
    db: &Db<Sim>,
    write: &str,
    choices: &Choices,
    factor: Factor,
) -> (Vec<Vec<Value>>, (u64, u64)) {
    let mut tx = db.begin().unwrap();
    let plan = plan_with(&tx, write, choices);
    check_text(&plan);
    note::take();
    let changed = exec::run_with(&mut tx, plan, factor)
        .unwrap()
        .rows_changed();
    let read = note::take();
    let left = "SELECT b.id FROM big b WHERE b.note IS NULL ORDER BY b.id";
    let left: std::collections::BTreeSet<String> = (query(&mut tx, left).iter())
        .map(|r| format!("{r:?}"))
        .collect();
    let gone: Vec<Vec<Value>> = (1..=400)
        .map(|i| vec![Value::Integer(i)])
        .filter(|r| !left.contains(&format!("{r:?}")))
        .collect();
    assert_eq!(gone.len() as u64, changed, "{write}");
    (gone, read)
}

fn ids(rows: &[Vec<Value>]) -> Vec<i64> {
    (rows.iter())
        .map(|r| match r[0] {
            Value::Integer(i) => i,
            ref other => panic!("{other:?}"),
        })
        .collect()
}

/// An index on `a` alone under `ORDER BY a, b`: read in its order, each run of one `a` sorted
/// by `b`, and stopped once the window is full.
#[test]
fn an_index_that_holds_the_first_keys() {
    let (_c, _magoi, db) = tables("sql_write_reads_runs");
    for write in [
        "UPDATE big SET note = 'x' ORDER BY a, b LIMIT 6",
        "DELETE FROM big ORDER BY a, b LIMIT 6",
        "UPDATE big SET note = 'x' ORDER BY a DESC, b LIMIT 3 OFFSET 2",
        "DELETE FROM big WHERE c <> 1 ORDER BY a DESC, b DESC LIMIT 5",
    ] {
        let plan = lines(&db.begin().unwrap(), write, &ordered(true));
        assert!(
            plan.iter().any(|l| l == "in order: the first 1 of 2 keys"),
            "{write}: {plan:#?}"
        );
        let (want, (by_id, walked)) = written(&db, write, &sorted(), Factor::Measured);
        assert_eq!((by_id, walked), (0, 400), "{write}: sorted");
        let (got, (by_id, walked)) = written(&db, write, &ordered(true), Factor::Fixed(0));
        assert_eq!(got, want, "{write}");
        assert!(by_id < 20 && walked == 0, "{write}: {by_id} {walked}");
    }
    // By hand: `a` 0 is ids 1 to 4, whose `b` are 7, 1, 8, 2; `a` 1 ids 5 to 8, whose `b` are
    // 9, 3, 10, 4: the first four, then ids 6 and 8.
    let text = "DELETE FROM big ORDER BY a, b LIMIT 6";
    let (got, _) = written(&db, text, &ordered(true), Factor::Fixed(0));
    assert_eq!(ids(&got), [1, 2, 3, 4, 6, 8]);
}

/// A read in an index's order that gives up with rows taken: they are written, and the
/// fallback reads the rest without them, for what is left of the window. At a factor of 25
/// the read gives up once it has read 15 of the 400 rows, the three of them with `c = 1`
/// (ids 1, 6 and 11, or 396, 391 and 386) one before the offset and two taken; an index that
/// holds the first keys has finished their runs but the last.
#[test]
fn a_read_that_gives_up_with_rows_taken() {
    let (_c, _magoi, db) = tables("sql_write_reads_carried");
    type Ways = fn(bool) -> Choices;
    let cases: [(&str, Ways, [i64; 5]); 4] = [
        (
            "UPDATE big SET note = 'x' WHERE c = 1 AND a < 90 ORDER BY a LIMIT 5 OFFSET 1",
            by_rule,
            [6, 11, 16, 21, 26],
        ),
        (
            "DELETE FROM big WHERE c = 1 AND a < 90 ORDER BY a DESC LIMIT 5 OFFSET 1",
            by_rule,
            [331, 336, 341, 346, 351],
        ),
        (
            "UPDATE big SET note = 'x' WHERE c = 1 ORDER BY a, b LIMIT 5 OFFSET 1",
            ordered,
            [6, 11, 16, 21, 26],
        ),
        (
            "DELETE FROM big WHERE c = 1 ORDER BY a DESC, b LIMIT 5 OFFSET 1",
            ordered,
            [371, 376, 381, 386, 391],
        ),
    ];
    for (write, ways, want) in cases {
        let plan = lines(&db.begin().unwrap(), write, &ways(true));
        assert!(
            plan.iter().any(|l| l.ends_with("index order")),
            "{write}: {plan:#?}"
        );
        for carried in [true, false] {
            let (got, read) = written(&db, write, &ways(carried), Factor::Fixed(25));
            assert_eq!(ids(&got), want, "{write}, carried on {carried}");
            assert!(read.0 >= 15 && read.1 > 0, "{write}: {read:?}");
        }
        let (got, _) = written(&db, write, &ways(true), Factor::Fixed(0));
        assert_eq!(ids(&got), want, "{write}");
    }
}

/// A made read in its index's order, of a set and of a bound, run: the rows of the window alone
/// are read by id, and given up before the first, its ranges sorted.
#[test]
fn a_made_read_in_its_index_order() {
    let (_c, _magoi, db) = tables("sql_write_reads_made");
    for (write, want) in [
        (
            "DELETE FROM big WHERE id IN (SELECT x FROM few) ORDER BY id DESC LIMIT 2 OFFSET 1",
            vec![3, 7],
        ),
        (
            "UPDATE big SET note = 'x' WHERE id IN (SELECT x FROM few) ORDER BY id LIMIT 2",
            vec![3, 7],
        ),
        (
            "DELETE FROM big WHERE a IN (SELECT x FROM few) ORDER BY a DESC LIMIT 4",
            vec![201, 202, 203, 204],
        ),
        (
            "UPDATE big SET id = id + 5000, note = 'x' \
             WHERE a >= (SELECT max(x) FROM few) ORDER BY a LIMIT 4",
            vec![201, 202, 203, 204],
        ),
    ] {
        let plan = lines(&db.begin().unwrap(), write, &ordered(true));
        assert!(
            plan.iter().any(|l| l.contains("made when the read opens"))
                && plan.iter().any(|l| l.ends_with("index order")),
            "{write}: {plan:#?}"
        );
        let (got, (by_id, _)) = written(&db, write, &ordered(true), Factor::Fixed(0));
        assert_eq!(ids(&got), want, "{write}");
        assert!(by_id <= 4, "{write}: {by_id}");
        let (got, _) = written(&db, write, &ordered(true), Factor::Fixed(u64::MAX));
        assert_eq!(ids(&got), want, "{write}, given up");
    }
}

/// An `UPDATE` whose assignments and filter name no column, or the index's alone, reads no
/// row but where an entry gives no value: a NULL and the lowest INTEGER, whose slots are all
/// zeros.
#[test]
fn an_update_reads_an_index_alone() {
    let (_c, _magoi, db) = setup_tables("sql_write_reads_alone");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE z (id INTEGER PRIMARY KEY, a INTEGER, note TEXT)",
        "CREATE INDEX z_a ON z (a)",
        "INSERT INTO z VALUES (1, 1, 'o'), (2, 2, 'o'), (3, 2, 'o'), (4, NULL, 'o'), \
         (5, -9223372036854775808, 'o'), (6, 3, 'o'), (7, 9, 'o')",
    ] {
        run(&mut tx, text).unwrap();
    }
    tx.commit().unwrap();
    for (write, line, read, want) in [
        (
            "UPDATE z SET note = 'x' WHERE a = 2",
            "rows: none read",
            0,
            vec![(2, Some(2), "x"), (3, Some(2), "x")],
        ),
        (
            "UPDATE z SET note = CAST(a AS TEXT) WHERE a >= 3",
            "rows: a from the index",
            0,
            vec![(6, Some(3), "3"), (7, Some(9), "9")],
        ),
        (
            "UPDATE z SET note = CAST(a AS TEXT) WHERE a <= 1",
            "rows: a from the index",
            1,
            vec![
                (1, Some(1), "1"),
                (5, Some(i64::MIN), "-9223372036854775808"),
            ],
        ),
        (
            "UPDATE z SET note = coalesce(CAST(a AS TEXT), 'was NULL') WHERE a IS NULL",
            "rows: a from the index",
            0,
            vec![(4, None, "was NULL")],
        ),
        (
            "UPDATE z SET note = coalesce(CAST(a AS TEXT), 'was NULL') ORDER BY a LIMIT 3",
            "rows: a from the index",
            2,
            vec![
                (1, Some(1), "1"),
                (4, None, "was NULL"),
                (5, Some(i64::MIN), "-9223372036854775808"),
            ],
        ),
        (
            "UPDATE z SET a = a + 1, note = 'up' WHERE a > 1",
            "rows: a from the index",
            0,
            vec![
                (2, Some(3), "up"),
                (3, Some(3), "up"),
                (6, Some(4), "up"),
                (7, Some(10), "up"),
            ],
        ),
    ] {
        let mut tx = db.begin().unwrap();
        let choices = match write.contains("ORDER BY") {
            true => ordered(true),
            false => Choices::default(),
        };
        let plan = lines(&tx, write, &choices);
        assert!(plan.iter().any(|l| l == line), "{write}: {plan:#?}");
        let plan = plan_with(&tx, write, &choices);
        check_text(&plan);
        note::take();
        let changed = exec::run_with(&mut tx, plan, Factor::Fixed(0)).unwrap();
        assert_eq!(changed.rows_changed(), want.len() as u64, "{write}");
        assert_eq!(note::take(), (read, 0), "{write}");
        let rows = query(
            &mut tx,
            "SELECT id, a, note FROM z WHERE note <> 'o' ORDER BY id",
        );
        let want: Vec<Vec<Value>> = (want.into_iter())
            .map(|(id, a, note)| {
                let a = a.map_or(Value::Null, Value::Integer);
                vec![Value::Integer(id), a, Value::text(note)]
            })
            .collect();
        assert_eq!(rows, want, "{write}");
    }
}
