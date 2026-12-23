//! The new reads' own tests (`docs/sql-new-reads-plan.md`, section 18): each read's
//! conditions as a table of cases, each cost of the plan worked by hand from its prices,
//! and each heuristic with its field on and off.

use super::support::{Sim, check_text, plan_with, query, run, setup_tables};
use crate::model::tables::{Tx, Value};
use crate::sql::exec::{self, Factor, HOLD_BYTES, WALK_FACTOR};
use crate::sql::plan::choose::{HOLD, KEPT, KEY, TRY};
use crate::sql::plan::{Analysed, Choices, LoopOrder, NewReads, Node, Reading, Reads, Tuning};
use crate::sql::{self, Params};

/// `p` and `q`, of `id`, `k` INTEGER, `r` REAL, `t` TEXT and `n` TEXT in `nocase`, no index
/// but their keys': `p` 20 rows, `q` 100, `k` the id modulo 10, `t` a letter of the id modulo
/// 3 and `n` its capital.
fn tables(name: &str) -> (impl Sized, impl Sized, Tx<Sim>) {
    let (c, engine, db) = setup_tables(name);
    let mut tx = db.begin().unwrap();
    for (table, rows) in [("p", 20), ("q", 100)] {
        run(
            &mut tx,
            &format!(
                "CREATE TABLE {table} (id INTEGER PRIMARY KEY, k INTEGER, r REAL, t TEXT, \
                 n TEXT COLLATE nocase)"
            ),
        )
        .unwrap();
        let values: Vec<String> = (1..=rows)
            .map(|i| {
                let letter = ["a", "b", "c"][i % 3];
                let k = match i % 11 {
                    0 => "NULL".to_string(),
                    _ => (i % 10).to_string(),
                };
                format!(
                    "({i}, {k}, {}.0, '{letter}', '{}')",
                    i % 10,
                    letter.to_uppercase()
                )
            })
            .collect();
        run(
            &mut tx,
            &format!("INSERT INTO {table} VALUES {}", values.join(", ")),
        )
        .unwrap();
    }
    (c, engine, tx)
}

/// The `keyed by:` lines of `text`'s plan under `choices`, trimmed.
fn keys(tx: &Tx<Sim>, text: &str, choices: &Choices) -> Vec<String> {
    let plan = plan_with(tx, &format!("EXPLAIN {text}"), choices);
    check_text(&plan);
    (plan.to_string().lines())
        .map(str::trim)
        .filter(|l| l.starts_with("keyed by: "))
        .map(str::to_string)
        .collect()
}

/// The loops as written, the reads chosen, with `new_reads`.
fn written(new_reads: NewReads) -> Choices {
    Choices {
        order: LoopOrder::Written,
        tuning: Some(Tuning::ALL),
        new_reads: Some(new_reads),
        ..Choices::default()
    }
}

/// Section 4's conditions: an equality of a bare column of the held table and a value of
/// the tables before it, compared as an index orders them in one type, TEXT in a collation
/// the handle has; every such equality of the step; with section 5's values, an expression;
/// never a bound, an INTEGER against a REAL, an expression of the held column, a table
/// under the reference, or with the read off.
#[test]
fn which_equalities_key_a_held_table() {
    let (_c, _magoi, tx) = tables("sql_new_reads_keys");
    let all = written(NewReads::ALL);
    let unvalued = written(NewReads {
        values: false,
        ..NewReads::ALL
    });
    let unkeyed = written(NewReads {
        keyed: false,
        ..NewReads::ALL
    });
    let join = |on: &str| format!("SELECT p.id, q.id FROM p JOIN q ON {on}");
    let cases: [(&str, &[&str], &[&str]); 11] = [
        (
            "q.k = p.k",
            &["keyed by: q.k = p.k"],
            &["keyed by: q.k = p.k"],
        ),
        (
            "p.k = q.k",
            &["keyed by: p.k = q.k"],
            &["keyed by: p.k = q.k"],
        ),
        (
            "q.n = p.n",
            &["keyed by: q.n COLLATE nocase = p.n"],
            &["keyed by: q.n COLLATE nocase = p.n"],
        ),
        (
            "q.t = p.t COLLATE nocase",
            &["keyed by: q.t COLLATE nocase = p.t"],
            &["keyed by: q.t COLLATE nocase = p.t"],
        ),
        (
            "q.k = p.k AND q.t = p.t",
            &["keyed by: q.k = p.k AND q.t COLLATE binary = p.t"],
            &["keyed by: q.k = p.k AND q.t COLLATE binary = p.t"],
        ),
        ("q.k = p.r", &[], &[]),
        ("q.k > p.k", &[], &[]),
        ("q.k + 0 = p.k", &[], &[]),
        ("q.k = p.k + 1", &["keyed by: q.k = p.k + 1"], &[]),
        ("q.k = p.k + q.id", &[], &[]),
        (
            "q.k = (SELECT max(x.k) FROM q x WHERE x.k < p.k)",
            &["keyed by: q.k = (subquery 0)"],
            &[],
        ),
    ];
    for (on, with_values, without) in cases {
        let text = join(on);
        assert_eq!(keys(&tx, &text, &all), with_values, "{text}");
        assert_eq!(keys(&tx, &text, &unvalued), without, "{text}");
        assert!(keys(&tx, &text, &unkeyed).is_empty(), "{text}");
    }
    // Inside a group an outer join fills, and never under the reference.
    let left = "SELECT p.id, q.id FROM p LEFT JOIN q ON q.k = p.k";
    assert_eq!(keys(&tx, left, &all), ["keyed by: q.k = p.k"]);
    let reference = Choices {
        order: LoopOrder::Written,
        reads: Reads::Held,
        ..Choices::default()
    };
    assert!(keys(&tx, left, &reference).is_empty());
}

/// Section 4's cost, by hand: `q`, 100 rows held behind `p`, 20, keyed by `q.k = p.k`, each
/// column of a tenth as many values as rows: its read 100, its hold `HOLD` a row, its key
/// `KEY * 100 * log2 100` once, and for each of `p`'s 20 rows a search of it, `KEY * log2 100`,
/// and the 10 rows it matches tried, `TRY` each. Unkeyed, `TRY` for each of the 100 rows an
/// outer row.
#[test]
fn a_keyed_hold_costs() {
    let (_c, _magoi, tx) = tables("sql_new_reads_key_cost");
    let text = "SELECT p.id, q.id FROM p JOIN q ON q.k = p.k";
    let step = |choices: &Choices| {
        let plan = plan_with(&tx, &format!("EXPLAIN ESTIMATE {text}"), choices);
        check_text(&plan);
        let Node::Join { steps, .. } = &plan.0 else {
            panic!("{plan:?}");
        };
        let keyed = matches!(steps[1].read, Reading::Held { keyed: Some(_), .. });
        (steps[1].estimate.cost, steps[1].estimate.keyed, keyed)
    };
    let log = 100f64.log2();
    let matched = 100.0 / 10.0;
    let keyed = 100.0 + HOLD * 100.0 + KEY * 100.0 * log + 20.0 * (KEY * log + TRY * matched);
    let (cost, noted, read) = step(&written(NewReads::ALL));
    assert!((cost - keyed).abs() < 1e-6, "{cost} {keyed}");
    assert!(noted && read);
    let unkeyed = 100.0 + HOLD * 100.0 + 20.0 * TRY * 100.0;
    let off = written(NewReads {
        keyed: false,
        ..NewReads::ALL
    });
    let (cost, noted, read) = step(&off);
    assert!((cost - unkeyed).abs() < 1e-6, "{cost} {unkeyed}");
    assert!(!noted && !read);
    let lines = plan_with(
        &tx,
        &format!("EXPLAIN ESTIMATE {text}"),
        &written(NewReads::ALL),
    )
    .to_string();
    assert!(
        lines.contains("for 20 outer rows, 100 rows held and keyed (guessed), 10 kept, cost"),
        "{lines}"
    );
}

/// Section 4's executor: the rows a key gives are those every held row tried gives, in the
/// same order, NULL keys matching nothing, in `nocase` and over two columns; with the bytes
/// for the rows but not for the key (8 a row) the rows are held and not keyed, and give the
/// same; and past the rows' bytes, read again. With the bytes for the key, it is made and not
/// dropped, the held rows' NULL keys left out of it; one byte short, dropped.
#[test]
fn a_key_gives_the_rows_every_held_row_gives() {
    let (_c, _magoi, mut tx) = tables("sql_new_reads_key_rows");
    let reference = Choices {
        order: LoopOrder::Written,
        reads: Reads::Held,
        ..Choices::default()
    };
    // Each statement's `ON`, and the columns of `q` a held row holds: those named
    // (`docs/sql-new-reads-plan.md`, section 13).
    for (on, held) in [
        ("q.k = p.k", "id, k"),
        ("q.n = p.n", "id, k, n"),
        ("q.k = p.k AND q.t = p.t", "id, k, t"),
        ("q.t = p.n COLLATE nocase", "id, k, t"),
        ("q.k = p.k + 1", "id, k"),
    ] {
        let rows_bytes: u64 = {
            let rows = query(&mut tx, &format!("SELECT {held} FROM q"));
            rows.iter().map(|r| exec::join::held_bytes(r)).sum()
        };
        let text = format!("SELECT p.id, q.id, q.k FROM p JOIN q ON {on} WHERE p.id < 15");
        let prepared = sql::prepare(&text).unwrap();
        let run_by = |tx: &mut Tx<Sim>, choices: &Choices, budget: u64| {
            let plan = sql::create_plan_with(tx, &prepared, &Params::new(), choices).unwrap();
            let rows = exec::run_held(tx, plan, Factor::Fixed(WALK_FACTOR), budget).unwrap();
            rows.rows().to_vec()
        };
        let want = run_by(&mut tx, &reference, HOLD_BYTES);
        assert!(!want.is_empty(), "{text}");
        let keyed = written(NewReads::ALL);
        for budget in [
            HOLD_BYTES,
            rows_bytes + 100 * 8,
            rows_bytes + 100 * 8 - 1,
            rows_bytes - 1,
        ] {
            exec::note::keys_dropped();
            assert_eq!(run_by(&mut tx, &keyed, budget), want, "{text} {budget}");
            let dropped = exec::note::keys_dropped();
            match budget {
                HOLD_BYTES => assert_eq!(dropped, 0, "{text} {budget}"),
                b if b == rows_bytes + 100 * 8 - 1 => assert!(dropped > 0, "{text} {budget}"),
                _ => {}
            }
        }
    }
}

/// `u` of 30 users (`k` the id modulo 7, `name` `n` and the id modulo 10) and `o` of 300
/// orders, 10 a user (`note` the user's name and the order's id modulo 3), an index on
/// `o.user_id` and one on `o.note`; `e`, as `o`, empty.
pub(super) fn shop(name: &str) -> (impl Sized, impl Sized, Tx<Sim>) {
    let (c, engine, db) = setup_tables(name);
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE u (id INTEGER PRIMARY KEY, k INTEGER, name TEXT)",
        "CREATE TABLE o (id INTEGER PRIMARY KEY, user_id INTEGER, note TEXT)",
        "CREATE INDEX o_user ON o (user_id)",
        "CREATE INDEX o_note ON o (note)",
        "CREATE TABLE e (id INTEGER PRIMARY KEY, user_id INTEGER, note TEXT)",
        "CREATE INDEX e_user ON e (user_id)",
    ] {
        run(&mut tx, text).unwrap();
    }
    let users: Vec<String> = (1..=30)
        .map(|i| format!("({i}, {}, 'n{}')", i % 7, i % 10))
        .collect();
    run(
        &mut tx,
        &format!("INSERT INTO u VALUES {}", users.join(", ")),
    )
    .unwrap();
    let orders: Vec<String> = (1..=300)
        .map(|i| {
            let user = (i - 1) % 30 + 1;
            format!("({i}, {user}, 'n{}-{}')", user % 10, i % 3)
        })
        .collect();
    run(
        &mut tx,
        &format!("INSERT INTO o VALUES {}", orders.join(", ")),
    )
    .unwrap();
    (c, engine, tx)
}

/// The plan's lines of `text` under `choices`, trimmed.
pub(super) fn lines(tx: &Tx<Sim>, text: &str, choices: &Choices) -> Vec<String> {
    let plan = plan_with(tx, &format!("EXPLAIN {text}"), choices);
    check_text(&plan);
    (plan.to_string().lines())
        .map(|l| l.trim().to_string())
        .collect()
}

/// A statement's rows, or its error's `Debug` form.
pub(super) type Ran = Result<Vec<Vec<Value>>, String>;

/// The rows of `text` under `choices`, every row by id read so (a factor of 0), with what was
/// read by id and walked.
pub(super) fn rows_read(tx: &mut Tx<Sim>, text: &str, choices: &Choices) -> (Ran, (u64, u64)) {
    let prepared = sql::prepare(text).unwrap();
    let plan = sql::create_plan_with(tx, &prepared, &Params::new(), choices).unwrap();
    check_text(&plan);
    exec::note::take();
    let got = exec::run_held(tx, plan, Factor::Fixed(0), HOLD_BYTES);
    let read = exec::note::take();
    (
        got.map(|r| r.rows().to_vec()).map_err(|e| format!("{e:?}")),
        read,
    )
}

/// The reference: the loops as written, every table scanned and held.
pub(super) fn reference() -> Choices {
    Choices {
        order: LoopOrder::Written,
        reads: Reads::Held,
        ..Choices::default()
    }
}

/// The loops as written, lookups wherever an index answers, with `new_reads`.
pub(super) fn lookups(new_reads: NewReads) -> Choices {
    Choices {
        order: LoopOrder::Written,
        reads: Reads::Lookups,
        new_reads: Some(new_reads),
        ..Choices::default()
    }
}

/// Section 5's three values, each a lookup's: an expression over the outer row, a correlated
/// scalar subquery and a `LIKE`'s stem of an outer column, each written as its expression; the
/// rows the reference's, in order; with the values off, `o` held.
#[test]
fn values_known_from_the_outer_row() {
    let (_c, _magoi, mut tx) = shop("sql_new_reads_values");
    let on = lookups(NewReads::ALL);
    let off = lookups(NewReads {
        values: false,
        ..NewReads::ALL
    });
    for (text, line) in [
        (
            "SELECT u.id, o.id FROM u JOIN o ON o.user_id = u.id + 1",
            "index o_user, for each outer row: user_id = u.id + 1",
        ),
        (
            "SELECT u.id, o.id FROM u JOIN o ON o.user_id = \
             (SELECT max(v.id) FROM u v WHERE v.k = u.k)",
            "index o_user, for each outer row: user_id = (subquery 0)",
        ),
        (
            "SELECT u.id, o.id FROM u JOIN o ON o.note LIKE concat(u.name, '-%')",
            "index o_note, for each outer row: note LIKE concat(u.name, '-%')",
        ),
        (
            "SELECT a.id, b.id FROM o a JOIN o b ON b.note LIKE a.note",
            "index o_note, for each outer row: note LIKE a.note",
        ),
    ] {
        let got = lines(&tx, text, &on);
        assert!(got.iter().any(|l| l == line), "{text}: {got:#?}");
        let unvalued = lines(&tx, text, &off);
        assert!(
            !unvalued.iter().any(|l| l.starts_with("lookup o")),
            "{text}: {unvalued:#?}"
        );
        let (want, _) = rows_read(&mut tx, text, &reference());
        assert!(want.as_ref().is_ok_and(|w| !w.is_empty()), "{text}");
        for choices in [&on, &off] {
            assert_eq!(rows_read(&mut tx, text, choices).0, want, "{text}");
        }
        // As chosen, the loops in another order: the same rows as a set.
        let sorted = |rows: Ran| {
            let mut rows = rows.unwrap();
            rows.sort_by_key(|r| format!("{r:?}"));
            rows
        };
        let chosen = rows_read(&mut tx, text, &Choices::default()).0;
        assert_eq!(sorted(chosen), sorted(want.clone()), "{text}");
    }
}

/// Section 5's value that fails: `u.id + 9223372036854775800` overflows for the users past
/// the seventh. It stays in the filter, and where it fails the lookup's walk drops it and the
/// table is held once (its rows walked once, not for each failing user): over `o` the
/// statement fails as the reference does; over `e`, empty, it gives what the reference gives.
/// With the scan held off, `o` is walked for each failing user.
#[test]
fn a_value_that_fails() {
    let (_c, _magoi, mut tx) = shop("sql_new_reads_fails");
    let held = lookups(NewReads::ALL);
    let walked = lookups(NewReads {
        hold_scan: false,
        ..NewReads::ALL
    });
    let text = "SELECT u.id, o.id FROM u JOIN o ON o.user_id = u.id + 9223372036854775800";
    let got = lines(&tx, text, &held);
    assert!(
        got.iter()
            .any(|l| l == "index o_user, for each outer row: user_id = u.id + 9223372036854775800"),
        "{got:#?}"
    );
    assert!(
        got.iter()
            .any(|l| l == "joining: o.user_id = u.id + 9223372036854775800"),
        "{got:#?}"
    );
    let (want, _) = rows_read(&mut tx, text, &reference());
    assert!(want.is_err(), "{want:?}");
    assert_eq!(rows_read(&mut tx, text, &held).0, want);
    // A first table that stops before the users that fail, and a later one with no row.
    let few = "SELECT u.id, o.id FROM u JOIN o ON o.user_id = u.id + 9223372036854775800 \
               WHERE u.id <= 7";
    let (want, _) = rows_read(&mut tx, few, &reference());
    assert!(want.is_ok(), "{want:?}");
    assert_eq!(rows_read(&mut tx, few, &held).0, want);
    let empty = "SELECT u.id, e.id FROM u JOIN e ON e.user_id = u.id + 9223372036854775800";
    let (want, _) = rows_read(&mut tx, empty, &reference());
    assert_eq!(want, Ok(Vec::new()));
    // The scan held once, against walked for each of the 23 users past the seventh: `e` is
    // empty, so `u`'s 30 rows are all that is walked held, and walked again 23 times not.
    let (got, (_, held_walked)) = rows_read(&mut tx, empty, &held);
    assert_eq!(got, want);
    let (got, (_, walked_walked)) = rows_read(&mut tx, empty, &walked);
    assert_eq!(got, want);
    assert_eq!(held_walked, 30, "held");
    assert_eq!(walked_walked, 30, "walked");
    let skip = "SELECT u.id, o.id FROM u JOIN o ON o.user_id = u.id + 9223372036854775800 \
                AND o.id < 0";
    let (want, _) = rows_read(&mut tx, skip, &reference());
    let (got, (_, held_walked)) = rows_read(&mut tx, skip, &held);
    assert_eq!(got, want);
    let (got, (_, walked_walked)) = rows_read(&mut tx, skip, &walked);
    assert_eq!(got, want);
    assert_eq!(held_walked, 30 + 300, "held once");
    assert_eq!(
        walked_walked,
        30 + 23 * 300,
        "walked for each user that fails"
    );
}

/// Section 6: 300 orders, ten of each of 30 users, each looking up its user: kept by its
/// value, 30 lookups and 270 answered from the rows kept (30 rows by id, not 300); not kept,
/// every order's user is the one before's only never, so its last key answers none; the rows
/// the reference's, in order, either way. A `LIMIT` stops the lookups early, and keeps none
/// it has not read whole.
#[test]
fn lookups_kept_by_their_values() {
    let (_c, _magoi, mut tx) = shop("sql_new_reads_kept");
    let text = "SELECT o.id, u.name FROM o JOIN u ON u.id = o.user_id";
    let kept = lookups(NewReads {
        margin: false,
        ..NewReads::ALL
    });
    let last = lookups(NewReads {
        kept_from: false,
        ..NewReads::ALL
    });
    let got = lines(&tx, text, &kept);
    assert!(got.iter().any(|l| l == "kept by: o.user_id"), "{got:#?}");
    assert!(
        !lines(&tx, text, &last)
            .iter()
            .any(|l| l.starts_with("kept by")),
        "the last key alone"
    );
    let (want, _) = rows_read(&mut tx, text, &reference());
    exec::note::kept_lookups();
    let (rows, (by_id, _)) = rows_read(&mut tx, text, &kept);
    assert_eq!(rows, want);
    assert_eq!((exec::note::kept_lookups(), by_id), (270, 30));
    let (rows, (by_id, _)) = rows_read(&mut tx, text, &last);
    assert_eq!(rows, want);
    assert_eq!((exec::note::kept_lookups(), by_id), (0, 300));
    let windowed = format!("{text} LIMIT 25");
    let (want, _) = rows_read(&mut tx, &windowed, &reference());
    let (rows, (by_id, _)) = rows_read(&mut tx, &windowed, &kept);
    assert_eq!(rows, want);
    assert_eq!((exec::note::kept_lookups(), by_id), (0, 25));
}

/// Section 6's last key: users in runs of equal `k` (the id over 5) each looking up the
/// orders of the user `k` names: with only the last key kept, each run's first looks up and
/// the rest of the run are answered from it, 30 users of 7 runs; the rows the reference's.
#[test]
fn the_last_key_kept() {
    let (_c, _magoi, mut tx) = shop("sql_new_reads_last");
    run(&mut tx, "UPDATE u SET k = id / 5").unwrap();
    let text = "SELECT u.id, o.id FROM u JOIN o ON o.user_id = u.k";
    let last = lookups(NewReads {
        kept_from: false,
        ..NewReads::ALL
    });
    let (want, _) = rows_read(&mut tx, text, &reference());
    exec::note::kept_lookups();
    let (rows, _) = rows_read(&mut tx, text, &last);
    assert_eq!(rows, want);
    assert_eq!(exec::note::kept_lookups(), 30 - 7);
    let off = lookups(NewReads {
        kept: false,
        ..NewReads::ALL
    });
    let (rows, _) = rows_read(&mut tx, text, &off);
    assert_eq!(rows, want);
    assert_eq!(exec::note::kept_lookups(), 0);
}

/// Section 6's cost, by hand: 300 orders looking up their users by `u_pkey`, analysed to hold
/// 30 values of `user_id` (`o_user`'s 10 rows a value), 10 times each: kept, 30 lookups and
/// `KEPT` for each of the 300 orders, where not kept each of the 300 looks up; the estimate's
/// line says the values. With the heuristic off (`kept_from`), none is kept; and none on
/// values guessed (the statistics not read: gate 1's decision), priced as not kept.
#[test]
fn a_kept_lookup_costs() {
    let (_c, _magoi, mut tx) = shop("sql_new_reads_kept_cost");
    run(&mut tx, "ANALYZE o").unwrap();
    let text = "SELECT o.id, u.name FROM o JOIN u ON u.id = o.user_id";
    let step = |choices: &Choices| {
        let plan = plan_with(&tx, &format!("EXPLAIN ESTIMATE {text}"), choices);
        check_text(&plan);
        let Node::Join { steps, .. } = &plan.0 else {
            panic!("{plan:?}");
        };
        (steps[1].estimate.cost, steps[1].estimate.values)
    };
    let looked_up = |new_reads: NewReads| Choices {
        reads: Reads::Lookups,
        lengths: Some(vec![300, 30]),
        statistics: Some(Analysed::Read),
        ..written(new_reads)
    };
    let (unkept, values) = step(&looked_up(NewReads {
        kept: false,
        ..NewReads::ALL
    }));
    assert_eq!(values, None);
    let each = unkept / 300.0;
    let guessed = Choices {
        statistics: Some(Analysed::Ignored),
        ..looked_up(NewReads::ALL)
    };
    assert_eq!(step(&guessed), (unkept, None), "not kept on a guess");
    let (kept, values) = step(&looked_up(NewReads::ALL));
    assert_eq!(values, Some(30.0));
    assert!(
        (kept - (30.0 * each + 300.0 * KEPT)).abs() < 1e-6,
        "{kept} {each}"
    );
    let (unweighed, values) = step(&looked_up(NewReads {
        kept_from: false,
        ..NewReads::ALL
    }));
    assert_eq!((unweighed, values), (unkept, None));
    let lines = plan_with(
        &tx,
        &format!("EXPLAIN ESTIMATE {text}"),
        &looked_up(NewReads::ALL),
    )
    .to_string();
    assert!(
        lines.contains("for 300 outer rows, looked up for 30 values, 1 rows read each (unique)"),
        "{lines}"
    );
}

/// Section 9 against the map: random aggregate queries of no `GROUP BY` over `g` (60 rows of
/// small domains, NULLs and ties, TEXT in `binary` and `nocase`, an index on `a`, `(a, b)`,
/// `(b, c)`, `t` and `n`) and `ge` (the same, empty), each a few of `count(*)`, `count` of a
/// column, `min` and `max`, now and then beside a column the group shows, under `WHERE`s an
/// index answers whole and some it does not, and a `HAVING` of an aggregate: the rows of the
/// read answered from the indexes those of the rows read and grouped, exactly; and with no
/// row read but a shown row's and an end's.
#[test]
fn aggregates_answered_from_an_index_give_the_maps() {
    let (_c, _magoi, db) = setup_tables("sql_new_reads_aggregates");
    let mut tx = db.begin().unwrap();
    let mut rng = crate::test_support::Rng::new(0x9a99);
    for table in ["g", "ge"] {
        run(
            &mut tx,
            &format!(
                "CREATE TABLE {table} (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, \
                 c INTEGER, t TEXT, n TEXT COLLATE nocase)"
            ),
        )
        .unwrap();
        for (name, columns) in [
            ("a", "a"),
            ("ab", "a, b"),
            ("bc", "b, c"),
            ("t", "t"),
            ("n", "n"),
        ] {
            let text = format!("CREATE INDEX {table}_{name} ON {table} ({columns})");
            run(&mut tx, &text).unwrap();
        }
    }
    let mut pick = |list: &[&'static str]| list[rng.below(list.len() as u64) as usize];
    let rows: Vec<String> = (1..=60)
        .map(|id| {
            let ints = ["NULL", "0", "1", "2"];
            let texts = ["NULL", "'x'", "'y'", "'Y'", "'X'"];
            let (a, b, c) = (
                pick(&ints),
                pick(&["NULL", "0", "1", "2", "3", "4"]),
                pick(&ints),
            );
            let (t, n) = (pick(&texts), pick(&texts));
            format!("({id}, {a}, {b}, {c}, {t}, {n})")
        })
        .collect();
    run(
        &mut tx,
        &format!("INSERT INTO g VALUES {}", rows.join(", ")),
    )
    .unwrap();
    let aggregates = [
        "count(*)", "count(a)", "count(b)", "count(c)", "min(a)", "max(a)", "min(b)", "max(b)",
        "min(c)", "max(c)", "min(t)", "max(t)", "min(n)", "max(n)",
    ];
    let wheres = [
        "",
        " WHERE a = 1",
        " WHERE a = 1 AND b > 1",
        " WHERE a = 1 AND b < 3",
        " WHERE a IS NULL",
        " WHERE b = 2",
        " WHERE b = 2 AND c >= 1",
        " WHERE b < 3",
        " WHERE a = 2 AND b IS NULL",
        " WHERE t = 'x'",
        " WHERE n = 'y'",
        " WHERE t LIKE 'x%'",
        " WHERE id > 10",
        " WHERE id > 10 AND a = 1",
    ];
    let reference = Choices {
        new_reads: Some(NewReads::NONE),
        ..Choices::default()
    };
    let (mut answered, mut compared, mut shown, mut filtered) = (0, 0, 0, 0);
    for round in 0..3_000 {
        let table = if round % 10 == 0 { "ge" } else { "g" };
        let count = 1 + rng.below(3) as usize;
        let mut items: Vec<&str> = (0..count)
            .map(|_| aggregates[rng.below(aggregates.len() as u64) as usize])
            .collect();
        if rng.one_in(3) {
            items.push(["id", "t", "n", "c"][rng.below(4) as usize]);
        }
        let where_ = wheres[rng.below(wheres.len() as u64) as usize];
        let having = if rng.one_in(5) {
            " HAVING count(*) > 3"
        } else {
            ""
        };
        let text = format!("SELECT {} FROM {table}{where_}{having}", items.join(", "));
        let want = query_with_choices(&mut tx, &text, &reference);
        let plan = plan_with(&tx, &text, &Choices::default());
        check_text(&plan);
        if let Node::Query {
            group: Some(group),
            filter,
            ..
        } = &plan.0
            && group.from_index.is_some()
        {
            answered += 1;
            filtered += usize::from(filter.is_some());
            shown += usize::from(items.len() > count && group.shown.is_some());
            exec::note::take();
            let got = query_with_choices(&mut tx, &text, &Choices::default());
            let (by_id, walked) = exec::note::take();
            // With a filter left, past its budget the rows are read and grouped.
            if filter.is_none() {
                assert_eq!(walked, 0, "{text}");
                assert!(by_id <= 2 * count as u64, "{text}: {by_id} rows by id");
            }
            assert_eq!(got, want, "{text}");
            // Under the one-row budget, every end with a filter left gives up.
            let was = exec::order::budget::set(true);
            let one_row = query_with_choices(&mut tx, &text, &Choices::default());
            exec::order::budget::set(was);
            assert_eq!(one_row, want, "{text}: the one-row budget");
            compared += 1;
        } else {
            assert_eq!(
                query_with_choices(&mut tx, &text, &Choices::default()),
                want,
                "{text}"
            );
        }
    }
    eprintln!("aggregates from an index: {answered} answered, {shown} showing a row");
    eprintln!("aggregates from an index: {compared} held, {filtered} with a filter left");
    assert!(
        answered > 250 && shown > 15 && filtered >= 15,
        "{answered} {shown} {filtered}"
    );
}

/// The rows of `text` planned by `choices`.
pub(super) fn query_with_choices(
    tx: &mut Tx<Sim>,
    text: &str,
    choices: &Choices,
) -> Vec<Vec<Value>> {
    let prepared = sql::prepare(text).unwrap();
    let plan = sql::create_plan_with(tx, &prepared, &Params::new(), choices).unwrap();
    let ran = exec::run_held(tx, plan, Factor::Fixed(WALK_FACTOR), HOLD_BYTES);
    ran.unwrap_or_else(|e| panic!("{text}: {e:?}"))
        .rows()
        .to_vec()
}

/// Section 9's `EXPLAIN` lines and cost: a count of an index's length, of a range, the two
/// ends of a column and a `max` that shows its row; a count with a `LIKE` left in the filter
/// read as before; `max` over a trailing column, showing its row, read as before.
#[test]
fn aggregates_answered_from_an_index_explained() {
    let (_c, _magoi, tx) = shop("sql_new_reads_aggregates_explained");
    let lines = |text: &str| lines(&tx, text, &Choices::default());
    let got = lines("SELECT count(*) FROM o");
    assert!(
        got.iter()
            .any(|l| l == "count(*) from: the length of index o_pkey"),
        "{got:#?}"
    );
    let got = lines("SELECT count(*) FROM o WHERE user_id = 3");
    assert!(
        got.iter()
            .any(|l| l == "count(*) from: index o_user: user_id = 3"),
        "{got:#?}"
    );
    let got = lines("SELECT min(user_id), max(user_id) FROM o");
    assert!(
        got.iter()
            .any(|l| l == "min(user_id) from: the first of index o_user: all")
            && got
                .iter()
                .any(|l| l == "max(user_id) from: the last of index o_user: all"),
        "{got:#?}"
    );
    let got = lines("SELECT max(user_id), note FROM o");
    assert!(
        got.iter()
            .any(|l| l == "max(user_id) from: the last of index o_user: all"),
        "{got:#?}"
    );
    let got = lines("SELECT count(*) FROM o WHERE note LIKE 'n1%'");
    assert!(!got.iter().any(|l| l.contains(" from: ")), "{got:#?}");
}

/// Section 9's row shown where an end finds no value (the review of 2 December 2026): the
/// first of its NULL point's only where the `WHERE`'s range admits the column's NULLs (no bound
/// on it, or `IS NULL`); where the range bounds the column, no row, though rows of its NULL lie
/// outside the range, a filter left or not. Against the map, as chosen and forced.
#[test]
fn an_end_with_no_value_shows_a_row_its_range_holds() {
    let (_c, _magoi, db) = setup_tables("sql_new_reads_end_nulls");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, c INTEGER, x INTEGER)",
        "CREATE INDEX t_c ON t (c)",
        "CREATE INDEX t_ac ON t (a, c)",
        "INSERT INTO t VALUES (1, 1, NULL, 1), (2, 1, 5, 0), (3, 2, NULL, 1), (4, 2, 7, 1)",
    ] {
        run(&mut tx, text).unwrap();
    }
    let reference = Choices {
        new_reads: Some(NewReads::NONE),
        ..Choices::default()
    };
    let mut answered = 0;
    for end in ["min", "max"] {
        for where_ in [
            " WHERE c > 10",
            " WHERE c < 0",
            " WHERE c BETWEEN 10 AND 20",
            " WHERE a = 1 AND c > 10",
            " WHERE a = 1 AND c < 0",
            " WHERE c > 10 AND x = 1",
            " WHERE a = 1 AND c > 10 AND x = 1",
            "",
            " WHERE c IS NULL",
            " WHERE a = 1",
            " WHERE a = 1 AND c IS NULL",
            " WHERE a = 3",
            " WHERE x = 1",
        ] {
            let text = format!("SELECT {end}(c), id FROM t{where_}");
            let want = query_with_choices(&mut tx, &text, &reference);
            for choices in [Choices::default(), forced()] {
                let plan = plan_with(&tx, &text, &choices);
                check_text(&plan);
                if let Node::Query {
                    group: Some(group), ..
                } = &plan.0
                    && group.from_index.is_some()
                {
                    answered += 1;
                }
                let got = query_with_choices(&mut tx, &text, &choices);
                assert_eq!(got, want, "{text}");
            }
        }
    }
    assert_eq!(answered, 42, "answered from an index");
}

/// Section 9's and 10's ends of a column in `nocase` (the review of 2 December 2026): the map
/// gives the spelling of the tie of the lowest id (`'A'` before `'a'`, `'b'` before `'B'`), so
/// an end whose value is not exact takes no index with a column after its own, which orders the
/// ties by it, neither answered from it nor read by hops along it; with one of no column after
/// its own, it is. Against the map, as chosen and forced.
#[test]
fn an_inexact_end_takes_no_index_with_a_column_after_it() {
    let (_c, _magoi, db) = setup_tables("sql_new_reads_end_nocase");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, k INTEGER, s TEXT COLLATE nocase, b INTEGER)",
        "CREATE INDEX t_sb ON t (s, b)",
        "CREATE INDEX t_ksb ON t (k, s, b)",
        "CREATE TABLE w (id INTEGER PRIMARY KEY, k INTEGER, s TEXT COLLATE nocase, b INTEGER)",
        "CREATE INDEX w_s ON w (s)",
        "CREATE INDEX w_ks ON w (k, s)",
    ] {
        run(&mut tx, text).unwrap();
    }
    for table in ["t", "w"] {
        let text = format!(
            "INSERT INTO {table} VALUES (1, 1, 'A', 2), (2, 1, 'a', 1), (3, 2, 'b', 5), \
             (4, 2, 'B', 3), (5, 2, 'c', 9), (6, 2, 'C', 8)"
        );
        run(&mut tx, &text).unwrap();
    }
    let reference = Choices {
        new_reads: Some(NewReads::NONE),
        ..Choices::default()
    };
    let (mut answered, mut hopped) = ((0, 0), (0, 0));
    for table in ["t", "w"] {
        for text in [
            "SELECT min(s) FROM {t}",
            "SELECT max(s) FROM {t}",
            "SELECT min(s), max(s) FROM {t}",
            "SELECT min(s) FROM {t} WHERE k = 1",
            "SELECT max(s) FROM {t} WHERE k = 2",
            "SELECT k, min(s) FROM {t} GROUP BY k",
            "SELECT k, max(s) FROM {t} GROUP BY k",
            "SELECT k, max(s), count(*) FROM {t} GROUP BY k",
        ] {
            let text = text.replace("{t}", table);
            let want = query_with_choices(&mut tx, &text, &reference);
            let plan = plan_with(&tx, &text, &forced());
            check_text(&plan);
            if let Node::Query {
                group: Some(group), ..
            } = &plan.0
            {
                let n = usize::from(group.from_index.is_some());
                let h = usize::from(group.hops.is_some());
                match table {
                    "t" => (answered.0, hopped.0) = (answered.0 + n, hopped.0 + h),
                    _ => (answered.1, hopped.1) = (answered.1 + n, hopped.1 + h),
                }
            }
            for choices in [Choices::default(), forced()] {
                let got = query_with_choices(&mut tx, &text, &choices);
                assert_eq!(got, want, "{text}");
            }
        }
    }
    assert_eq!((answered, hopped), ((0, 5), (0, 3)));
}

/// Section 9's edges: `x op ANY` and `ALL` of an uncorrelated subquery of a bare column, its
/// `WHERE` answered whole by an index of which it is the next column, against the subquery's
/// rows run (`NewReads::NONE`): the same rows, over values with NULLs, ties, `nocase`, a
/// range with no row and one with only NULLs; and with a `LIMIT` in the subquery, its rows run.
#[test]
fn a_quantified_comparisons_edges_from_an_index() {
    let (_c, _magoi, db) = setup_tables("sql_new_reads_edges");
    let mut tx = db.begin().unwrap();
    run(
        &mut tx,
        "CREATE TABLE e (id INTEGER PRIMARY KEY, g INTEGER, k INTEGER, n TEXT COLLATE nocase)",
    )
    .unwrap();
    run(&mut tx, "CREATE INDEX e_gk ON e (g, k)").unwrap();
    run(&mut tx, "CREATE INDEX e_n ON e (n)").unwrap();
    run(
        &mut tx,
        "INSERT INTO e VALUES (1, 1, 5, 'a'), (2, 1, NULL, 'B'), (3, 1, 2, 'b'), \
         (4, 2, NULL, NULL), (5, 2, NULL, 'A'), (6, 3, 7, 'c'), (7, 3, 7, NULL)",
    )
    .unwrap();
    run(
        &mut tx,
        "CREATE TABLE x (id INTEGER PRIMARY KEY, v INTEGER, s TEXT COLLATE nocase)",
    )
    .unwrap();
    run(
        &mut tx,
        "INSERT INTO x VALUES (1, 1, 'a'), (2, 3, 'b'), (3, 6, 'B'), (4, 7, 'c'), (5, NULL, NULL), \
         (6, 9, 'd')",
    )
    .unwrap();
    let reference = Choices {
        new_reads: Some(NewReads::NONE),
        ..Choices::default()
    };
    let mut read = 0;
    for op in ["<", "<=", ">", ">="] {
        for quantifier in ["ANY", "ALL"] {
            for (subquery, edges) in [
                ("SELECT k FROM e WHERE g = 1", true),
                ("SELECT k FROM e WHERE g = 2", true),
                ("SELECT k FROM e WHERE g = 9", true),
                ("SELECT k FROM e WHERE g = 3 AND k > 6", true),
                ("SELECT g FROM e", true),
                ("SELECT k FROM e WHERE g = 1 LIMIT 1", false),
                ("SELECT k FROM e WHERE id > 2", false),
            ] {
                let text = format!("SELECT id FROM x WHERE v {op} {quantifier} ({subquery})");
                let got = lines(&tx, &text, &Choices::default());
                let from = got.iter().any(|l| l.contains("its edges from: index e_gk"));
                assert_eq!(from, edges, "{text}: {got:#?}");
                read += usize::from(from);
                let want = query_with_choices(&mut tx, &text, &reference);
                assert_eq!(
                    query_with_choices(&mut tx, &text, &Choices::default()),
                    want,
                    "{text}"
                );
            }
            let text = format!("SELECT id FROM x WHERE s {op} {quantifier} (SELECT n FROM e)");
            let got = lines(&tx, &text, &Choices::default());
            assert!(
                got.iter().any(|l| l.contains("its edges from: index e_n")),
                "{got:#?}"
            );
            let want = query_with_choices(&mut tx, &text, &reference);
            assert_eq!(
                query_with_choices(&mut tx, &text, &Choices::default()),
                want,
                "{text}"
            );
        }
    }
    assert_eq!(read, 4 * 2 * 5);
}

/// The margin off: every new read taken wherever it applies.
pub(super) fn forced() -> Choices {
    Choices {
        new_reads: Some(NewReads {
            margin: false,
            ..NewReads::ALL
        }),
        ..Choices::default()
    }
}

/// Section 10 against the map: random groupings of `h` (80 rows of small domains, NULLs and
/// ties, `d` NOT NULL, TEXT in `binary` and `nocase`, indexes on `a`, `(a, b)`, `(a, b, c)`,
/// `n`, `(n, b)` and `t`) and `he` (the same, empty), their keys the first columns of an index
/// after a `WHERE`'s points or not, each a few of `count(*)`, `count` of a column, `min`, `max`
/// and `sum`, now and then beside a column the group shows, with a `HAVING`, the groups read
/// backwards and a `LIMIT`. With the margin off, wherever the plan reads by hops: the rows the
/// map gives (`NewReads::NONE`), in its order, with no row walked; and under the one-row
/// budget, given up and grouped as before. As chosen, the map's rows too, and the plan with the
/// hops off but for the hops' own words: the numbers gathered to weigh them move no pick.
#[test]
fn groups_by_hops_give_the_maps() {
    let (_c, _magoi, db) = setup_tables("sql_new_reads_hops");
    let mut tx = db.begin().unwrap();
    let mut rng = crate::test_support::Rng::new(0x4095);
    for table in ["h", "he"] {
        run(
            &mut tx,
            &format!(
                "CREATE TABLE {table} (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, \
                 c INTEGER, d INTEGER NOT NULL, t TEXT, n TEXT COLLATE nocase)"
            ),
        )
        .unwrap();
        for (name, columns) in [
            ("a", "a"),
            ("ab", "a, b"),
            ("abc", "a, b, c"),
            ("n", "n"),
            ("nb", "n, b"),
            ("t", "t"),
        ] {
            let text = format!("CREATE INDEX {table}_{name} ON {table} ({columns})");
            run(&mut tx, &text).unwrap();
        }
    }
    let mut pick = |list: &[&'static str]| list[rng.below(list.len() as u64) as usize];
    let rows: Vec<String> = (1..=80)
        .map(|id| {
            let ints = ["NULL", "0", "1", "2"];
            let texts = ["NULL", "'x'", "'y'", "'Y'", "'X'"];
            let (a, b, c) = (
                pick(&ints),
                pick(&["NULL", "0", "1", "2", "3", "4"]),
                pick(&ints),
            );
            let (d, t, n) = (pick(&["0", "1", "2", "3"]), pick(&texts), pick(&texts));
            format!("({id}, {a}, {b}, {c}, {d}, {t}, {n})")
        })
        .collect();
    run(
        &mut tx,
        &format!("INSERT INTO h VALUES {}", rows.join(", ")),
    )
    .unwrap();
    let groupings: [(&str, &[&str]); 7] = [
        ("a", &["", " WHERE a IS NULL", " WHERE id > 10"]),
        (
            "b",
            &[" WHERE a = 1", " WHERE a = 0", " WHERE a IS NULL", ""],
        ),
        ("a, b", &["", " WHERE a = 2"]),
        (
            "c",
            &[" WHERE a = 1 AND b = 2", " WHERE a = 2 AND b IS NULL"],
        ),
        ("n", &["", " WHERE n = 'y'"]),
        ("b", &[" WHERE n = 'x'", " WHERE n IS NULL"]),
        ("t", &["", " WHERE t > 'x'"]),
    ];
    let aggregates = [
        "count(*)", "count(d)", "count(b)", "min(b)", "max(b)", "min(c)", "max(c)", "max(n)",
        "min(t)", "sum(d)",
    ];
    let reference = Choices {
        new_reads: Some(NewReads::NONE),
        ..Choices::default()
    };
    let no_hops = Choices {
        new_reads: Some(NewReads {
            hops: false,
            ..NewReads::ALL
        }),
        ..Choices::default()
    };
    let (mut hopped, mut shown, mut backward, mut stopped, mut prefixed, mut nocase) =
        (0, 0, 0, 0, 0, 0);
    let mut firsts = 0;
    for round in 0..3_000 {
        let table = if round % 10 == 0 { "he" } else { "h" };
        let (keys, wheres) = groupings[rng.below(groupings.len() as u64) as usize];
        let where_ = wheres[rng.below(wheres.len() as u64) as usize];
        let mut items: Vec<String> = Vec::new();
        if rng.one_in(2) {
            items.push(keys.to_string());
        }
        for _ in 0..1 + rng.below(3) {
            items.push(aggregates[rng.below(aggregates.len() as u64) as usize].to_string());
        }
        if rng.one_in(3) {
            items.push(["id", "c", "t", "n", "d"][rng.below(5) as usize].to_string());
        }
        let having = ["", "", " HAVING count(*) > 2", " HAVING max(b) > 1"][rng.below(4) as usize];
        let descending: Vec<String> = keys.split(", ").map(|k| format!("{k} DESC")).collect();
        let order = match rng.below(4) {
            0 => format!(" ORDER BY {}", descending.join(", ")),
            1 => format!(" ORDER BY {keys}"),
            _ => String::new(),
        };
        let limit = [" LIMIT 2", " LIMIT 1 OFFSET 1", "", ""][rng.below(4) as usize];
        let text = format!(
            "SELECT {} FROM {table}{where_} GROUP BY {keys}{having}{order}{limit}",
            items.join(", ")
        );
        let want = query_with_choices(&mut tx, &text, &reference);
        let plan = plan_with(&tx, &text, &forced());
        check_text(&plan);
        if let Node::Query {
            group: Some(group), ..
        } = &plan.0
            && let Some(hops) = &group.hops
        {
            hopped += 1;
            shown += usize::from(hops.shows.is_some());
            backward += usize::from(group.backward);
            firsts += usize::from(hops.first);
            stopped += usize::from(hops.stop.is_some());
            prefixed += usize::from(!hops.prefix.is_empty());
            nocase += usize::from(hops.index.ends_with("_n") || hops.index.ends_with("_nb"));
            exec::note::take();
            let got = query_with_choices(&mut tx, &text, &forced());
            let (_, walked) = exec::note::take();
            assert_eq!(walked, 0, "{text}");
            assert_eq!(got, want, "{text}");
            let was = exec::order::budget::set(true);
            let one_row = query_with_choices(&mut tx, &text, &forced());
            exec::order::budget::set(was);
            assert_eq!(one_row, want, "{text}: the one-row budget");
        } else {
            assert_eq!(
                query_with_choices(&mut tx, &text, &forced()),
                want,
                "{text}"
            );
        }
        let chosen = query_with_choices(&mut tx, &text, &Choices::default());
        assert_eq!(chosen, want, "{text}: as chosen");
        // The numbers a block gathers to weigh its hops move no pick: as chosen, its plan is
        // the plan with the hops off, but for the hops' own words.
        let explained = format!("EXPLAIN {text}");
        let chosen = plan_with(&tx, &explained, &Choices::default()).to_string();
        let chosen: Vec<&str> = (chosen.lines())
            .filter(|l| {
                !l.trim_start().starts_with("gives up after: ")
                    || !l.ends_with(" groups, then: its rows")
            })
            .map(|l| l.find(", by hops of index ").map_or(l, |at| &l[..at]))
            .collect();
        let no_hops = plan_with(&tx, &explained, &no_hops).to_string();
        assert_eq!(
            chosen.join(
                "
"
            ),
            no_hops.trim_end(),
            "{text}"
        );
    }
    eprintln!("groups by hops: {hopped} read, {shown} showing a row, {backward} backwards");
    eprintln!("groups by hops: {firsts} backwards reading a point's first again");
    eprintln!("groups by hops: {stopped} stopped, {prefixed} under points, {nocase} in nocase");
    assert!(
        hopped > 150 && shown > 40 && backward > 30 && stopped > 60 && prefixed > 60 && nocase > 30,
        "{hopped} {shown} {backward} {stopped} {prefixed} {nocase}"
    );
    assert!(firsts >= 5 && firsts < backward, "{firsts} of {backward}");
}

/// Section 10's `EXPLAIN` lines and heuristic, on `o` (300 rows, 30 users) and `s` (2,000 rows,
/// `status` the id modulo 3, `w` the id, each indexed). With the margin off, every grouping by
/// hops, with no budget. Not analysed, on trial: a budget of the hops `TRIAL_SHARE` of the read
/// pays for, 3 groups of `s` (a hop and its count some 63 rows walked, no row read: gate 2,
/// worked below), none of `o`, and none with
/// the trial off; past it the rows read and grouped. Analysed: `EXPECTED_TIMES` times the
/// statistics' 3 groups a budget, those groups' cost the block's; `w`'s 2,000 groups and `o`'s
/// 30 cost more than the read, and are read as before. The groups by hops, forwards and
/// backwards, the map's rows, with no row walked.
#[test]
fn groups_by_hops_explained_and_weighed() {
    use crate::sql::plan::choose::TRIAL_SHARE;
    use crate::sql::plan::order;
    let (_c, _magoi, mut tx) = shop("sql_new_reads_hops_weighed");
    run(
        &mut tx,
        "CREATE TABLE s (id INTEGER PRIMARY KEY, status INTEGER, w INTEGER)",
    )
    .unwrap();
    run(&mut tx, "CREATE INDEX s_status ON s (status)").unwrap();
    run(&mut tx, "CREATE INDEX s_w ON s (w)").unwrap();
    let rows: Vec<String> = (1..=2000)
        .map(|i| format!("({i}, {}, {i})", i % 3))
        .collect();
    run(
        &mut tx,
        &format!("INSERT INTO s VALUES {}", rows.join(", ")),
    )
    .unwrap();
    let by_user = "SELECT user_id, count(*) FROM o GROUP BY user_id";
    let by_status = "SELECT status, count(*) FROM s GROUP BY status";
    let by_w = "SELECT w, count(*) FROM s GROUP BY w";
    let group = |got: &[String]| got.iter().find(|l| l.starts_with("group by ")).cloned();
    let gives_up = |got: &[String]| {
        (got.iter())
            .find(|l| l.starts_with("gives up after: "))
            .cloned()
    };
    for (text, line) in [
        (by_user, "group by user_id, by hops of index o_user"),
        (by_status, "group by status, by hops of index s_status"),
        (by_w, "group by w, by hops of index s_w"),
    ] {
        let got = lines(&tx, text, &forced());
        assert_eq!(group(&got).as_deref(), Some(line), "{got:#?}");
        assert_eq!(gives_up(&got), None, "{got:#?}");
    }
    let got = lines(&tx, by_status, &Choices::default());
    assert_eq!(
        group(&got).as_deref(),
        Some("group by status, by hops of index s_status"),
        "{got:#?}"
    );
    let on_trial = "gives up after: 3 groups, then: its rows";
    assert_eq!(gives_up(&got).as_deref(), Some(on_trial), "{got:#?}");
    let got = lines(&tx, by_user, &Choices::default());
    assert_eq!(group(&got).as_deref(), Some("group by user_id"), "{got:#?}");
    let trial_off = Choices {
        new_reads: Some(NewReads {
            on_trial: false,
            ..NewReads::ALL
        }),
        ..Choices::default()
    };
    let got = lines(&tx, by_status, &trial_off);
    assert_eq!(group(&got).as_deref(), Some("group by status"), "{got:#?}");
    let reference = Choices {
        new_reads: Some(NewReads::NONE),
        ..Choices::default()
    };
    let backwards = "SELECT status, count(*) FROM s GROUP BY status ORDER BY status DESC";
    let gave_up = query_with_choices(&mut tx, by_status, &Choices::default());
    assert_eq!(gave_up, query_with_choices(&mut tx, by_status, &reference));
    run(&mut tx, "ANALYZE").unwrap();
    let got = lines(&tx, &format!("ESTIMATE {by_status}"), &Choices::default());
    let budget = (order::expected_times() * 3.0).ceil();
    assert_eq!(
        gives_up(&got),
        Some(format!("gives up after: {budget} groups, then: its rows")),
        "{got:#?}"
    );
    // The block's cost, 3 groups a hop and a count each, no row read (gate 2): the hop of the
    // trial.
    let cost: f64 = (got.iter())
        .find_map(|l| l.strip_prefix("estimate: 2000 rows read (guessed), 3 kept, cost "))
        .unwrap_or_else(|| panic!("{got:#?}"))
        .parse()
        .unwrap();
    let hop = cost / 3.0;
    assert!((60.0..66.0).contains(&hop), "{got:#?}");
    assert_eq!((TRIAL_SHARE * 2000.0 / hop).floor(), 3.0, "{hop}");
    for text in [by_w, by_user] {
        let got = lines(&tx, text, &Choices::default());
        assert!(!group(&got).unwrap().contains("by hops"), "{got:#?}");
    }
    for text in [by_status, backwards] {
        let got = lines(&tx, text, &Choices::default());
        assert!(
            group(&got).unwrap().contains(", by hops of index s_status"),
            "{got:#?}"
        );
        let (got, (_, walked)) = rows_read(&mut tx, text, &Choices::default());
        assert_eq!(walked, 0, "{text}");
        assert_eq!(
            got,
            Ok(query_with_choices(&mut tx, text, &reference)),
            "{text}"
        );
    }
}

/// The steps' and the block's reads of `plan`, `Debug` forms, for a merged read's count.
fn merged_reads(plan: &crate::sql::Plan) -> usize {
    format!("{:?}", plan.0).matches("Merged(Merged {").count()
}

/// Section 11 against the reference: random `WHERE`s over `m` (120 rows of small domains,
/// NULLs, TEXT in `binary` and `nocase`, indexes on `a`, `b`, `c`, `(a, b)` and `n`) and `me`
/// (the same, empty), an `OR` of two to five arms each an index's point, range, `IN`, `IS
/// NULL` or stem, or an `AND` of them, beside other conjuncts; and the same `WHERE`s on `m`
/// held in a join with `j`. With the margin off, every read through several indexes taken:
/// the rows of every table scanned (`NewReads::NONE`, the reference's reads), in order, by id
/// and by a walk (factors 0 and `u64::MAX`), a join's sorted; as chosen, the same.
#[test]
fn several_indexes_give_the_scans_rows() {
    let (_c, _magoi, db) = setup_tables("sql_new_reads_merged");
    let mut tx = db.begin().unwrap();
    let mut rng = crate::test_support::Rng::new(0x1111);
    for table in ["m", "me"] {
        run(
            &mut tx,
            &format!(
                "CREATE TABLE {table} (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER,                  c INTEGER, n TEXT COLLATE nocase)"
            ),
        )
        .unwrap();
        for (name, columns) in [
            ("a", "a"),
            ("b", "b"),
            ("c", "c"),
            ("ab", "a, b"),
            ("n", "n"),
        ] {
            let text = format!("CREATE INDEX {table}_{name} ON {table} ({columns})");
            run(&mut tx, &text).unwrap();
        }
    }
    run(
        &mut tx,
        "CREATE TABLE j (id INTEGER PRIMARY KEY, k INTEGER)",
    )
    .unwrap();
    let rows: Vec<String> = (1..=30).map(|i| format!("({i}, {})", i % 6)).collect();
    run(
        &mut tx,
        &format!("INSERT INTO j VALUES {}", rows.join(", ")),
    )
    .unwrap();
    let mut pick = |list: &[&'static str]| list[rng.below(list.len() as u64) as usize];
    let rows: Vec<String> = (1..=120)
        .map(|id| {
            let ints = ["NULL", "0", "1", "2", "3", "4", "5"];
            let (a, b, c) = (pick(&ints), pick(&ints), pick(&ints));
            let n = pick(&["NULL", "'x'", "'X'", "'xy'", "'y'", "'Yz'"]);
            format!("({id}, {a}, {b}, {c}, {n})")
        })
        .collect();
    run(
        &mut tx,
        &format!("INSERT INTO m VALUES {}", rows.join(", ")),
    )
    .unwrap();
    let arms = [
        "a = 1",
        "a = 2 AND b = 3",
        "a IN (3, 4)",
        "a IS NULL",
        "b = 2",
        "b > 3",
        "b BETWEEN 1 AND 2",
        "c = 0",
        "c < 1",
        "c IS NULL",
        "n = 'x'",
        "n LIKE 'y%'",
        "id < 10",
        "id > 115",
    ];
    let others = ["", " AND c <> 5", " AND n IS NOT NULL", " AND a + 0 >= 0"];
    let forced = forced();
    let reference = Choices {
        new_reads: Some(NewReads::NONE),
        ..Choices::default()
    };
    let (mut or_read, mut and_read, mut joined) = (0, 0, 0);
    for round in 0..1_500 {
        let table = if round % 10 == 0 { "me" } else { "m" };
        let count = 2 + rng.below(4) as usize;
        let chosen: Vec<&str> = (0..count)
            .map(|_| arms[rng.below(arms.len() as u64) as usize])
            .collect();
        let condition = match rng.one_in(3) {
            true => chosen[..2].join(" AND "),
            false => format!("({})", chosen.join(" OR ")),
        };
        let other = others[rng.below(others.len() as u64) as usize];
        let text = match rng.one_in(4) {
            true => {
                let condition = condition.replace("id ", "m.id ");
                format!(
                    "SELECT m.id, j.id FROM j JOIN {table} m ON m.c = j.k WHERE {condition}{other}                      ORDER BY m.id, j.id"
                )
            }
            false => format!("SELECT id, a, n FROM {table} WHERE {condition}{other}"),
        };
        let want = query_with_choices(&mut tx, &text, &reference);
        let plan = plan_with(&tx, &text, &forced);
        check_text(&plan);
        let merged = merged_reads(&plan);
        if merged > 0 {
            let form = format!("{:?}", plan.0);
            or_read += usize::from(form.contains("all: false"));
            and_read += usize::from(form.contains("all: true"));
            joined += usize::from(text.contains(" JOIN "));
        }
        for factor in [0, u64::MAX] {
            let prepared = sql::prepare(&text).unwrap();
            let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &forced).unwrap();
            let got = exec::run_held(&mut tx, plan, Factor::Fixed(factor), HOLD_BYTES)
                .unwrap_or_else(|e| panic!("{text}: {e:?}"));
            assert_eq!(got.rows(), &want[..], "{text}: at {factor}");
        }
        let chosen = query_with_choices(&mut tx, &text, &Choices::default());
        assert_eq!(chosen, want, "{text}: as chosen");
    }
    eprintln!("several indexes: {or_read} joined, {and_read} met, {joined} in a join");
    assert!(
        or_read > 300 && and_read > 100 && joined > 50,
        "{or_read} {and_read} {joined}"
    );
}

/// The cost of `text`'s plan of one table, as its `EXPLAIN ESTIMATE` writes it, and its lines.
pub(super) fn cost_of(tx: &Tx<Sim>, text: &str, choices: &Choices) -> (f64, Vec<String>) {
    let got = lines(tx, &format!("ESTIMATE {text}"), choices);
    let cost = (got.iter())
        .find_map(|l| l.strip_prefix("estimate: ")?.split(", cost ").nth(1))
        .unwrap_or_else(|| panic!("{got:#?}"))
        .parse()
        .unwrap();
    (cost, got)
}

/// Section 11's heuristics and costs, on `w` (2,000 rows, `a` the id modulo 400, `b` modulo 2,
/// `d` modulo 200, `e` modulo 150, `f` modulo 3, each indexed, `c` modulo 7 with none), analysed. `a = 1 OR d = 2` by cost:
/// joined, 15 rows counted, its cost the two searches its single reads pay, a slot a row and the rows
/// by id, worked from those reads' own estimates; beside a range of the key, taken by cost,
/// and with `NewReads::or_by_cost` off not (the range takes something). `e = 1 AND f = 1`:
/// `f`'s part reads 667 slots, 15 + 67, past `MET_SHARE` of `e`'s read, 15 + 141 for its 14 rows,
/// so `e` alone; with the share off, met, its 5 rows costing 144 in all. `a = 1 AND f = 1`: past
/// it too. Not numbered (nothing counted, not analysed), an `OR` only where the block would
/// scan. The `EXPLAIN` lines; the rows the reference's.
#[test]
fn several_indexes_weighed() {
    use crate::sql::plan::Counts;
    use crate::sql::plan::choose::{SLOT, by_id};
    let (_c, _magoi, db) = setup_tables("sql_new_reads_merged_weighed");
    let mut tx = db.begin().unwrap();
    run(
        &mut tx,
        "CREATE TABLE w (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, c INTEGER, d INTEGER, \
         e INTEGER, f INTEGER)",
    )
    .unwrap();
    for column in ["a", "b", "d", "e", "f"] {
        run(&mut tx, &format!("CREATE INDEX w_{column} ON w ({column})")).unwrap();
    }
    let rows: Vec<String> = (1..=2000)
        .map(|i| {
            let (a, b, c, d) = (i % 400, i % 2, i % 7, i % 200);
            format!("({i}, {a}, {b}, {c}, {d}, {}, {})", i % 150, i % 3)
        })
        .collect();
    run(
        &mut tx,
        &format!("INSERT INTO w VALUES {}", rows.join(", ")),
    )
    .unwrap();
    let reference = Choices {
        new_reads: Some(NewReads::NONE),
        ..Choices::default()
    };
    let but = |change: fn(&mut NewReads)| {
        let mut new_reads = NewReads::ALL;
        change(&mut new_reads);
        Choices {
            new_reads: Some(new_reads),
            ..Choices::default()
        }
    };
    let chosen = Choices::default();
    // Not numbered: an `OR` stands in for the scan, and only there.
    let never = Choices {
        counts: Some(Counts::Never),
        ..Choices::default()
    };
    let got = lines(&tx, "SELECT id FROM w WHERE a = 1 OR d = 2", &never);
    assert!(got.iter().any(|l| l == "any of:"), "{got:#?}");
    let got = lines(
        &tx,
        "SELECT id FROM w WHERE (a = 1 OR d = 2) AND id > 10",
        &never,
    );
    assert!(!got.iter().any(|l| l == "any of:"), "{got:#?}");
    run(&mut tx, "ANALYZE").unwrap();
    // By cost, the two single reads' searches, a slot a row, and the rows by id.
    let one = |text: &str, rows: f64| {
        let (cost, got) = cost_of(&tx, text, &chosen);
        assert!(got.iter().any(|l| l.starts_with("index ")), "{got:#?}");
        cost - SLOT * rows - (by_id(Tuning::ALL, 2000.0) * rows).min(2000.0)
    };
    let (search_a, search_d) = (
        one("SELECT id FROM w WHERE a = 1", 5.0),
        one("SELECT id FROM w WHERE d = 2", 10.0),
    );
    let text = "SELECT id FROM w WHERE a = 1 OR d = 2";
    let (cost, got) = cost_of(&tx, text, &chosen);
    for line in [
        "any of:",
        "index w_a: a = 1",
        "index w_d: d = 2",
        "ids: sorted",
    ] {
        assert!(got.iter().any(|l| l == line), "{line}: {got:#?}");
    }
    assert!(
        (got.iter()).any(|l| l.starts_with("estimate: 15 rows read (counted), 15 kept")),
        "{got:#?}"
    );
    let by_hand =
        search_a + search_d + SLOT * 15.0 + (by_id(Tuning::ALL, 2000.0) * 15.0).min(2000.0);
    assert!(
        (cost - by_hand).abs() < 1.0,
        "{cost} against {by_hand}: {got:#?}"
    );
    // Beside a range of the key: by cost, and with the weighing off, the range.
    let text = "SELECT id FROM w WHERE (a = 1 OR d = 2) AND id > 10";
    let got = lines(&tx, text, &chosen);
    assert!(got.iter().any(|l| l == "any of:"), "{got:#?}");
    let got = lines(&tx, text, &but(|n| n.or_by_cost = false));
    assert!(!got.iter().any(|l| l == "any of:"), "{got:#?}");
    assert!(got.iter().any(|l| l == "index w_pkey: id > 10"), "{got:#?}");
    // The key's part, 400 slots, 15 + 40, over a quarter of `e`'s read and under a half: met.
    let text = "SELECT c FROM w WHERE e = 1 AND id < 401";
    let got = lines(&tx, text, &chosen);
    assert!(got.iter().any(|l| l == "all of:"), "{got:#?}");
    // `f`'s part past `MET_SHARE`: `e` alone; met with the share off.
    for text in [
        "SELECT id FROM w WHERE a = 1 AND f = 1",
        "SELECT id FROM w WHERE e = 1 AND f = 1",
    ] {
        let got = lines(&tx, text, &chosen);
        assert!(!got.iter().any(|l| l == "all of:"), "{got:#?}");
    }
    let text = "SELECT id FROM w WHERE e = 1 AND f = 1";
    let (_, got) = cost_of(&tx, text, &but(|n| n.met_share = false));
    for line in ["all of:", "index w_e: e = 1", "index w_f: f = 1"] {
        assert!(got.iter().any(|l| l == line), "{line}: {got:#?}");
    }
    assert!(
        (got.iter()).any(|l| l.starts_with("estimate: ") && l.contains(" rows read (counted)")),
        "{got:#?}"
    );
    // The rows the reference's, every way.
    for text in [
        "SELECT id FROM w WHERE a = 1 OR d = 2",
        "SELECT id FROM w WHERE (a = 1 OR d = 2) AND id > 10",
        "SELECT id FROM w WHERE a = 1 AND b = 1",
        "SELECT id FROM w WHERE a = 1 AND b = 0",
        "SELECT id FROM w WHERE e = 1 AND f = 1",
        "SELECT c FROM w WHERE e = 1 AND id < 401",
    ] {
        let want = query_with_choices(&mut tx, text, &reference);
        for choices in [
            chosen.clone(),
            never.clone(),
            but(|n| n.met_share = false),
            but(|n| n.or_by_cost = false),
            forced(),
        ] {
            assert_eq!(query_with_choices(&mut tx, text, &choices), want, "{text}");
        }
    }
}

/// Section 11's writes: random `UPDATE`s and `DELETE`s of `m` (80 rows, indexes on `a`, `b`
/// and `n`) whose `WHERE` is an `OR` or an `AND` over them, each in a transaction of its own
/// from one base, with the margin off (read through several indexes wherever they apply) and as
/// the reference reads them (`NewReads::NONE`): the same rows changed, and the same table after.
#[test]
fn writes_through_several_indexes() {
    let (_c, _magoi, db) = setup_tables("sql_new_reads_merged_writes");
    let mut tx = db.begin().unwrap();
    let mut rng = crate::test_support::Rng::new(0x2222);
    run(
        &mut tx,
        "CREATE TABLE m (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, n TEXT COLLATE nocase)",
    )
    .unwrap();
    for column in ["a", "b", "n"] {
        run(&mut tx, &format!("CREATE INDEX m_{column} ON m ({column})")).unwrap();
    }
    let mut pick = |list: &[&'static str]| list[rng.below(list.len() as u64) as usize];
    let rows: Vec<String> = (1..=80)
        .map(|id| {
            let ints = ["NULL", "0", "1", "2", "3"];
            let (a, b) = (pick(&ints), pick(&ints));
            let n = pick(&["NULL", "'x'", "'X'", "'y'"]);
            format!("({id}, {a}, {b}, {n})")
        })
        .collect();
    run(
        &mut tx,
        &format!("INSERT INTO m VALUES {}", rows.join(", ")),
    )
    .unwrap();
    tx.commit().unwrap();
    let arms = [
        "a = 1",
        "a IS NULL",
        "b = 2",
        "b > 2",
        "n = 'x'",
        "id < 5",
        "a IN (2, 3)",
    ];
    let statements = [
        "UPDATE m SET b = b + 1, n = 'z' WHERE {}",
        "UPDATE m SET a = NULL WHERE {}",
        "DELETE FROM m WHERE {}",
    ];
    let reference = Choices {
        new_reads: Some(NewReads::NONE),
        ..Choices::default()
    };
    let mut merged = 0;
    for _ in 0..300 {
        let (x, y) = (
            arms[rng.below(arms.len() as u64) as usize],
            arms[rng.below(arms.len() as u64) as usize],
        );
        let condition = match rng.one_in(2) {
            true => format!("{x} OR {y}"),
            false => format!("{x} AND {y}"),
        };
        let template = statements[rng.below(statements.len() as u64) as usize];
        let text = template.replace("{}", &condition);
        let mut changed = Vec::new();
        for choices in [forced(), reference.clone()] {
            let mut tx = db.begin().unwrap();
            let prepared = sql::prepare(&text).unwrap();
            let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &choices).unwrap();
            if choices == forced() {
                merged += merged_reads(&plan);
            }
            let ran = exec::run_held(&mut tx, plan, Factor::Fixed(WALK_FACTOR), HOLD_BYTES)
                .unwrap_or_else(|e| panic!("{text}: {e:?}"));
            let after = query(&mut tx, "SELECT * FROM m ORDER BY id");
            changed.push((ran.rows_changed(), after));
        }
        assert_eq!(changed[0], changed[1], "{text}");
    }
    eprintln!("writes through several indexes: {merged}");
    assert!(merged > 150, "{merged}");
}

/// Section 12 against the reference: random `WHERE`s over `k` (150 rows of small domains,
/// NULLs, TEXT in `nocase`; indexes on `(a, b)`, `(a, c)`, `(n, b)` and `(b, n)`) and `ke` (the
/// same, empty), each condition on the later columns of an index (a point, a range, an `IN`,
/// `IS NULL`, a stem), now and then beside one on a first column (no skip), alone and held in
/// a join with `j`. With the margin off, every skip taken: the rows of every table scanned
/// (`NewReads::NONE`), in order, by id and by a walk, and under a budget of one hop given up
/// onto the scan; as chosen, the same. And `UPDATE`s and `DELETE`s through a skip, against the
/// reference's table after.
#[test]
fn skips_give_the_scans_rows() {
    let (_c, _magoi, db) = setup_tables("sql_new_reads_skips");
    let mut tx = db.begin().unwrap();
    let mut rng = crate::test_support::Rng::new(0x3333);
    for table in ["k", "ke"] {
        run(
            &mut tx,
            &format!(
                "CREATE TABLE {table} (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, \
                 c INTEGER, n TEXT COLLATE nocase)"
            ),
        )
        .unwrap();
        for (name, columns) in [
            ("ab", "a, b"),
            ("ac", "a, c"),
            ("nb", "n, b"),
            ("bn", "b, n"),
        ] {
            let text = format!("CREATE INDEX {table}_{name} ON {table} ({columns})");
            run(&mut tx, &text).unwrap();
        }
    }
    run(
        &mut tx,
        "CREATE TABLE j (id INTEGER PRIMARY KEY, k INTEGER)",
    )
    .unwrap();
    let rows: Vec<String> = (1..=20).map(|i| format!("({i}, {})", i % 4)).collect();
    run(
        &mut tx,
        &format!("INSERT INTO j VALUES {}", rows.join(", ")),
    )
    .unwrap();
    let mut pick = |list: &[&'static str]| list[rng.below(list.len() as u64) as usize];
    let rows: Vec<String> = (1..=150)
        .map(|id| {
            let ints = ["NULL", "0", "1", "2", "3"];
            let (a, b, c) = (pick(&ints), pick(&ints), pick(&ints));
            let n = pick(&["NULL", "'x'", "'X'", "'xy'", "'y'"]);
            format!("({id}, {a}, {b}, {c}, {n})")
        })
        .collect();
    run(
        &mut tx,
        &format!("INSERT INTO k VALUES {}", rows.join(", ")),
    )
    .unwrap();
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    let conditions = [
        "b = 1",
        "b IN (0, 2)",
        "b IS NULL",
        "b > 1",
        "b BETWEEN 1 AND 2",
        "c = 3",
        "c < 2",
        "n LIKE 'x%'",
        "n = 'X'",
        "b = 2 AND c = 1",
        "a = 1 AND b = 2",
    ];
    let reference = Choices {
        new_reads: Some(NewReads::NONE),
        ..Choices::default()
    };
    let (mut skipped, mut joined) = (0, 0);
    for round in 0..800 {
        let table = if round % 10 == 0 { "ke" } else { "k" };
        let condition = conditions[rng.below(conditions.len() as u64) as usize];
        let text = match rng.one_in(4) {
            // `j` has none of the condition's columns.
            true => format!(
                "SELECT x.id, j.id FROM j JOIN {table} x ON x.c = j.k WHERE {condition} \
                 ORDER BY x.id, j.id"
            ),
            false => format!("SELECT id, b, n FROM {table} WHERE {condition}"),
        };
        let want = query_with_choices(&mut tx, &text, &reference);
        let plan = plan_with(&tx, &text, &forced());
        check_text(&plan);
        let skips = format!("{:?}", plan.0).matches("Skipped(Skipped {").count();
        skipped += usize::from(skips > 0);
        joined += usize::from(skips > 0 && text.contains(" JOIN "));
        for (factor, one_hop) in [(0, false), (u64::MAX, false), (WALK_FACTOR, true)] {
            let prepared = sql::prepare(&text).unwrap();
            let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &forced()).unwrap();
            let was = exec::order::budget::set(one_hop);
            let got = exec::run_held(&mut tx, plan, Factor::Fixed(factor), HOLD_BYTES);
            exec::order::budget::set(was);
            let got = got.unwrap_or_else(|e| panic!("{text}: {e:?}"));
            assert_eq!(
                got.rows(),
                &want[..],
                "{text}: at {factor}, one hop {one_hop}"
            );
        }
        let chosen = query_with_choices(&mut tx, &text, &Choices::default());
        assert_eq!(chosen, want, "{text}: as chosen");
    }
    eprintln!("skips: {skipped} read past a first column, {joined} in a join");
    assert!(skipped > 500 && joined > 100, "{skipped} {joined}");
    // Writes through a skip, each in a transaction of its own from one base.
    for template in [
        "UPDATE k SET c = c + 1, n = 'z' WHERE {}",
        "UPDATE k SET b = NULL WHERE {}",
        "DELETE FROM k WHERE {}",
    ] {
        for condition in ["b = 1", "b > 1", "c = 3", "n LIKE 'x%'"] {
            let text = template.replace("{}", condition);
            let mut after = Vec::new();
            for choices in [forced(), reference.clone()] {
                let mut tx = db.begin().unwrap();
                let prepared = sql::prepare(&text).unwrap();
                let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &choices).unwrap();
                if choices == forced() {
                    assert!(format!("{:?}", plan.0).contains("Skipped("), "{text}");
                }
                let ran = exec::run_held(&mut tx, plan, Factor::Fixed(WALK_FACTOR), HOLD_BYTES)
                    .unwrap_or_else(|e| panic!("{text}: {e:?}"));
                after.push((
                    ran.rows_changed(),
                    query(&mut tx, "SELECT * FROM k ORDER BY id"),
                ));
            }
            assert_eq!(after[0], after[1], "{text}");
        }
    }
}

/// Section 12's heuristic, its `EXPLAIN` lines and its cost. With searches priced at `SEARCH`
/// (`Tuning::searches` off), on `one` and `five` (2,000 rows each, `(s, at, z)` indexed, `s`
/// of 1 value and of 5), analysed, `at = 20 AND z = 3`: a hop and its value's range cost two
/// searches, no row by id (the index's entries give `s`: section 14, the review of 2 December
/// 2026), and `one`'s single value within `EXPECTED_TIMES` of the scan is
/// taken, its budget 4 values; `five`'s five are not. Not analysed, at the default prices,
/// where the block scans, on trial: 2,000 rows pay for a hop of `TRIAL_SHARE`, 400 do not, and
/// with the trial off none. The rows the reference's every way.
#[test]
fn skips_weighed() {
    use crate::sql::plan::choose::{SEARCH, SLOT, by_id};
    let (_c, _magoi, db) = setup_tables("sql_new_reads_skips_weighed");
    let mut tx = db.begin().unwrap();
    for (table, values, length) in [("one", 1, 2000), ("five", 5, 2000), ("few", 5, 400)] {
        run(
            &mut tx,
            &format!(
                "CREATE TABLE {table} (id INTEGER PRIMARY KEY, s INTEGER, at INTEGER, z INTEGER)"
            ),
        )
        .unwrap();
        run(
            &mut tx,
            &format!("CREATE INDEX {table}_s ON {table} (s, at, z)"),
        )
        .unwrap();
        let rows: Vec<String> = (1..=length)
            .map(|i| format!("({i}, {}, {}, {})", i % values, i % 400, i % 7))
            .collect();
        run(
            &mut tx,
            &format!("INSERT INTO {table} VALUES {}", rows.join(", ")),
        )
        .unwrap();
    }
    let reference = Choices {
        new_reads: Some(NewReads::NONE),
        ..Choices::default()
    };
    let trial_off = Choices {
        new_reads: Some(NewReads {
            on_trial: false,
            ..NewReads::ALL
        }),
        ..Choices::default()
    };
    let text = |table: &str| format!("SELECT id FROM {table} WHERE at = 20 AND z = 3");
    let gives_up = |got: &[String]| {
        (got.iter())
            .find(|l| l.starts_with("gives up after: "))
            .cloned()
    };
    // Not analysed: on trial where the block scans.
    let got = lines(&tx, &text("one"), &Choices::default());
    assert!(
        got.iter()
            .any(|l| l == "index one_s, past s: at = 20 AND z = 3"),
        "{got:#?}"
    );
    assert!(
        gives_up(&got).is_some_and(|l| l.ends_with(" values of s, then: a scan")),
        "{got:#?}"
    );
    let got = lines(&tx, &text("few"), &Choices::default());
    assert!(!got.iter().any(|l| l.contains(", past s: ")), "{got:#?}");
    let got = lines(&tx, &text("one"), &trial_off);
    assert!(!got.iter().any(|l| l.contains(", past s: ")), "{got:#?}");
    run(&mut tx, "ANALYZE").unwrap();
    // Analysed, a search at `SEARCH`.
    let priced = Choices {
        tuning: Some(Tuning {
            searches: false,
            ..Tuning::ALL
        }),
        ..Choices::default()
    };
    let (cost, got) = cost_of(&tx, &text("one"), &priced);
    assert!(
        got.iter().any(|l| l.starts_with("index one_s, past s: ")),
        "{got:#?}"
    );
    let budget = (crate::sql::plan::order::expected_times() * 1.0).ceil();
    assert_eq!(
        gives_up(&got),
        Some(format!(
            "gives up after: {budget} values of s, then: a scan"
        )),
        "{got:#?}"
    );
    // One value: a hop (a search, its value from the entry) and its range's search; then the
    // rows, a fraction of one, a slot and a row by id each.
    let by_id = by_id(Tuning::ALL, 2000.0);
    let hop = 2.0 * SEARCH;
    assert!(
        cost >= hop && cost <= hop + SLOT + by_id,
        "{cost}: {got:#?}"
    );
    let got = lines(&tx, &text("five"), &priced);
    assert!(!got.iter().any(|l| l.contains(", past s: ")), "{got:#?}");
    for table in ["one", "five", "few"] {
        let text = text(table);
        let want = query_with_choices(&mut tx, &text, &reference);
        for choices in [
            Choices::default(),
            priced.clone(),
            trial_off.clone(),
            forced(),
        ] {
            assert_eq!(query_with_choices(&mut tx, &text, &choices), want, "{text}");
        }
    }
}

/// The places of the columns each table of `plan` reads, where not every one: a block's one
/// source's, a join's steps' in order, or a write's target's.
fn columns_read(plan: &crate::sql::Plan) -> Vec<Option<Vec<usize>>> {
    use crate::sql::plan::Source;
    let of = |source: &Source| match source {
        Source::Table(_, alias) => alias.columns().map(<[usize]>::to_vec),
        _ => None,
    };
    match &plan.0 {
        Node::Query { source, .. } => vec![of(source)],
        Node::Join { steps, .. } => steps.iter().map(|s| of(&s.source)).collect(),
        Node::Update { table, .. } | Node::Delete { table, .. } => {
            vec![table.1.columns().map(<[usize]>::to_vec)]
        }
        other => panic!("{other:?}"),
    }
}

/// Section 13's lists: a block's one table reads the columns its outputs, sort keys and the
/// filter its read leaves name (not those of a conjunct an index answers); a join's tables
/// those any part of the join names, a lookup's outer columns among them; an `UPDATE` its
/// assigned values' and its filter's, a `DELETE` its filter's (none, where an index answers
/// it); every column with the read off. A large value no expression names is never read.
#[test]
fn the_columns_a_block_names() {
    let (_c, _magoi, mut tx) = shop("sql_new_reads_columns_named");
    let read =
        |tx: &Tx<Sim>, text: &str, choices: &Choices| columns_read(&plan_with(tx, text, choices));
    let chosen = Choices::default();
    // `o`: id 0, user_id 1, note 2; `u`: id 0, k 1, name 2.
    for (text, want) in [
        ("SELECT id FROM o WHERE user_id = 3", vec![Some(vec![0])]),
        (
            "SELECT id FROM o WHERE user_id = 3 AND note LIKE 'n%'",
            vec![Some(vec![0, 2])],
        ),
        ("SELECT * FROM o WHERE user_id = 3", vec![None]),
        ("SELECT count(*) FROM o", vec![Some(vec![])]),
        (
            "SELECT note FROM o WHERE user_id = 3 ORDER BY id",
            vec![Some(vec![0, 2])],
        ),
        (
            "SELECT u.name FROM u JOIN o ON o.user_id = u.id",
            vec![Some(vec![0, 2]), Some(vec![1])],
        ),
        (
            "UPDATE o SET note = 'x' WHERE user_id = 3",
            vec![Some(vec![])],
        ),
        (
            "UPDATE o SET note = concat(note, 'x') WHERE user_id = 3",
            vec![Some(vec![2])],
        ),
        ("DELETE FROM o WHERE note = 'n1-1'", vec![Some(vec![])]),
        ("DELETE FROM u WHERE name = 'n3'", vec![Some(vec![2])]),
    ] {
        let mut got = read(&tx, text, &chosen);
        // A join's steps in their loops' order: compare by the tables written.
        if got.len() == 2 && text.contains(" JOIN ") {
            let plan = plan_with(&tx, text, &chosen);
            let Node::Join { steps, .. } = &plan.0 else {
                unreachable!()
            };
            if steps[0].start != 0 {
                got.reverse();
            }
        }
        assert_eq!(got, want, "{text}");
        let off = Choices {
            new_reads: Some(NewReads {
                named: false,
                ..NewReads::ALL
            }),
            ..Choices::default()
        };
        assert!(read(&tx, text, &off).iter().all(Option::is_none), "{text}");
    }
    // A large value no expression names is never read.
    run(
        &mut tx,
        "CREATE TABLE big (id INTEGER PRIMARY KEY, k INTEGER, doc TEXT)",
    )
    .unwrap();
    for i in 1..=5 {
        let text = format!(
            "INSERT INTO big VALUES ({i}, {}, '{}')",
            i % 2,
            "d".repeat(400)
        );
        run(&mut tx, &text).unwrap();
    }
    crate::model::tables::loaded();
    assert_eq!(query(&mut tx, "SELECT id FROM big WHERE k = 1").len(), 3);
    assert_eq!(
        query(&mut tx, "SELECT count(*) FROM big WHERE k = 1").len(),
        1
    );
    let joined = "SELECT b.id, u.name FROM big b JOIN u ON u.id = b.k";
    assert_eq!(query(&mut tx, joined).len(), 3);
    assert_eq!(crate::model::tables::loaded(), 0);
    // Named, it is read for every row the scan reads, before the filter.
    assert_eq!(query(&mut tx, "SELECT doc FROM big WHERE k = 1").len(), 3);
    assert_eq!(crate::model::tables::loaded(), 5);
}

/// Section 13 against the reference: random queries and writes over `w` (a large TEXT value
/// in some rows), alone and joined, an item a correlated subquery that captures a column the
/// rest of the block does not name, groupings by hops forced: the rows the reference gives
/// reading every column, and after a write the same table.
#[test]
fn named_columns_give_the_references_rows() {
    let (_c, _magoi, db) = setup_tables("sql_new_reads_named_reference");
    let mut tx = db.begin().unwrap();
    let mut rng = crate::test_support::Rng::new(0x1313);
    run(
        &mut tx,
        "CREATE TABLE w (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, c INTEGER, d TEXT)",
    )
    .unwrap();
    run(&mut tx, "CREATE INDEX w_a ON w (a)").unwrap();
    run(&mut tx, "CREATE INDEX w_ab ON w (a, b)").unwrap();
    run(
        &mut tx,
        "CREATE TABLE j (id INTEGER PRIMARY KEY, k INTEGER)",
    )
    .unwrap();
    let rows: Vec<String> = (1..=8).map(|i| format!("({i}, {})", i % 4)).collect();
    run(
        &mut tx,
        &format!("INSERT INTO j VALUES {}", rows.join(", ")),
    )
    .unwrap();
    for i in 1..=60 {
        let d = match i % 7 {
            0 => "NULL".to_string(),
            1 => format!("'{}'", "L".repeat(300)),
            _ => format!("'d{i}'"),
        };
        let row = format!("({i}, {}, {}, {}, {d})", i % 4, i % 3, i % 5);
        run(&mut tx, &format!("INSERT INTO w VALUES {row}")).unwrap();
    }
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    let reference = Choices {
        new_reads: Some(NewReads::NONE),
        ..Choices::default()
    };
    let queries = [
        "SELECT id FROM w WHERE a = 1",
        "SELECT c, b FROM w WHERE a = 2 AND c > 1 ORDER BY b, id",
        "SELECT a, count(*), max(b) FROM w GROUP BY a",
        "SELECT a, (SELECT count(*) FROM j WHERE j.k = w.c) FROM w GROUP BY a",
        "SELECT a, max(b), c FROM w GROUP BY a",
        "SELECT w.id, j.id FROM w JOIN j ON j.k = w.c WHERE w.a = 1 ORDER BY w.id, j.id",
        "SELECT j.id, w.b FROM j JOIN w ON w.a = j.k ORDER BY j.id, w.b, w.id",
        "SELECT id FROM w WHERE EXISTS (SELECT 1 FROM j WHERE j.k = w.c) AND a = 3",
        "SELECT length(d) FROM w WHERE b = 1 ORDER BY id",
        "SELECT DISTINCT c FROM w WHERE a = 0 ORDER BY c",
    ];
    for _ in 0..3 {
        for text in queries {
            let want = query_with_choices(&mut tx, text, &reference);
            for choices in [Choices::default(), forced()] {
                assert_eq!(query_with_choices(&mut tx, text, &choices), want, "{text}");
            }
        }
    }
    let writes = [
        "UPDATE w SET c = c + 1 WHERE a = {}",
        "UPDATE w SET d = 'x' WHERE b = {} AND c > 1",
        "DELETE FROM w WHERE a = {}",
        "DELETE FROM w WHERE c = {} AND d IS NOT NULL",
    ];
    for _ in 0..20 {
        let template = writes[rng.below(writes.len() as u64) as usize];
        let text = template.replace("{}", &rng.below(4).to_string());
        let mut after = Vec::new();
        for choices in [Choices::default(), reference.clone()] {
            let mut tx = db.begin().unwrap();
            let prepared = sql::prepare(&text).unwrap();
            let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &choices).unwrap();
            let ran = exec::run_held(&mut tx, plan, Factor::Fixed(WALK_FACTOR), HOLD_BYTES)
                .unwrap_or_else(|e| panic!("{text}: {e:?}"));
            after.push((
                ran.rows_changed(),
                query(&mut tx, "SELECT * FROM w ORDER BY id"),
            ));
        }
        assert_eq!(after[0], after[1], "{text}");
    }
}

/// Section 13's price of a held row: `ROW_BYTES` times the share of its table's columns the
/// join names, no fewer than `NAMED_BYTES`. With the estimate's bound on held bytes set
/// between the two prices of `u`'s 30 rows (2 of its 3 columns named, 85 bytes a row against
/// 128), `u` is held with `NewReads::named_bytes` on and read for each outer row with it off;
/// one column of a table of ten named is priced at `NAMED_BYTES`, not 12.8. The rows the
/// reference's every way.
#[test]
fn a_held_row_priced_by_its_columns_named() {
    use crate::sql::plan::choose::{HOLD_LIMIT, NAMED_BYTES, ROW_BYTES};
    let (_c, _magoi, mut tx) = shop("sql_new_reads_named_bytes");
    let text = "SELECT o.id, u.name FROM o JOIN u ON u.k = o.user_id";
    let how = |tx: &Tx<Sim>, text: &str, choices: &Choices| {
        let got = lines(tx, &format!("ESTIMATE {text}"), choices);
        let line = (got.iter())
            .find(|l| l.starts_with("estimate: for "))
            .unwrap_or_else(|| panic!("{got:#?}"))
            .clone();
        line.contains(" rows held")
    };
    let on = written(NewReads::ALL);
    let off = written(NewReads {
        named_bytes: false,
        ..NewReads::ALL
    });
    let named = (ROW_BYTES as f64 * 2.0 / 3.0).max(NAMED_BYTES);
    let between = ((30.0 * named + 30.0 * ROW_BYTES as f64) / 2.0) as u64;
    let was = HOLD_LIMIT.replace(Some(between));
    let (held_on, held_off) = (how(&tx, text, &on), how(&tx, text, &off));
    HOLD_LIMIT.set(Some(30 * ROW_BYTES + 1));
    let (wide_on, wide_off) = (how(&tx, text, &on), how(&tx, text, &off));
    HOLD_LIMIT.set(was);
    assert!(held_on && !held_off, "{between}: {held_on} {held_off}");
    assert!(wide_on && wide_off);
    // One column of ten named: `NAMED_BYTES`, so that 30 rows past 30 times 12.8 bytes but
    // within 30 times 32 are held, and within 30 times 12.8 alone are not.
    let columns: Vec<String> = (0..9).map(|i| format!("c{i} INTEGER")).collect();
    run(
        &mut tx,
        &format!(
            "CREATE TABLE ten (id INTEGER PRIMARY KEY, {})",
            columns.join(", ")
        ),
    )
    .unwrap();
    let rows: Vec<String> = (1..=30)
        .map(|i| format!("({i}, {})", vec![(i % 4).to_string(); 9].join(", ")))
        .collect();
    run(
        &mut tx,
        &format!("INSERT INTO ten VALUES {}", rows.join(", ")),
    )
    .unwrap();
    let text = "SELECT o.id FROM o JOIN ten ON ten.c0 = o.user_id";
    let was = HOLD_LIMIT.replace(Some((30.0 * NAMED_BYTES) as u64 + 1));
    let floor = how(&tx, text, &on);
    HOLD_LIMIT.set(Some((30.0 * NAMED_BYTES) as u64 - 1));
    let under = how(&tx, text, &on);
    HOLD_LIMIT.set(was);
    assert!(floor && !under, "{floor} {under}");
    let reference = Choices {
        new_reads: Some(NewReads::NONE),
        ..Choices::default()
    };
    for text in [
        "SELECT o.id, u.name FROM o JOIN u ON u.k = o.user_id ORDER BY o.id, u.name",
        "SELECT o.id FROM o JOIN ten ON ten.c0 = o.user_id ORDER BY o.id",
    ] {
        let want = query_with_choices(&mut tx, text, &reference);
        for choices in [on.clone(), off.clone(), Choices::default()] {
            assert_eq!(query_with_choices(&mut tx, text, &choices), want, "{text}");
        }
    }
}

/// A table for section 14: `z`, 40 rows, `a` INTEGER with NULLs and the lowest INTEGER (a
/// prefix of all zeros), `b` INTEGER NOT NULL, `n` TEXT in `binary`, `m` TEXT in `nocase`;
/// indexes on `a`, `(a, b)`, `n` and `m`.
pub(super) fn alone_table(tx: &mut Tx<Sim>) {
    run(
        tx,
        "CREATE TABLE z (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER NOT NULL, n TEXT, \
         m TEXT COLLATE nocase)",
    )
    .unwrap();
    for index in [
        "CREATE INDEX z_a ON z (a)",
        "CREATE INDEX z_ab ON z (a, b)",
        "CREATE INDEX z_n ON z (n)",
        "CREATE INDEX z_m ON z (m)",
    ] {
        run(tx, index).unwrap();
    }
    for i in 1..=40i64 {
        let a = match i {
            7 => i64::MIN.to_string(),
            _ if i % 9 == 0 => "NULL".to_string(),
            _ => (i % 5).to_string(),
        };
        let m = match i % 2 {
            0 => format!("M{}", i % 4),
            _ => format!("m{}", i % 4),
        };
        let row = format!("({i}, {a}, {}, 'n{}', '{m}')", i % 3, i % 4);
        run(tx, &format!("INSERT INTO z VALUES {row}")).unwrap();
    }
}

/// Section 14's reads of an index alone, each against the reference (`NewReads::NONE`), rows
/// and order: the index's first column from its entries (`a` and the key), a column the read's
/// points fix (`n` in `binary`, `a` and `b` of `z_ab` under two points of `a`, each range its
/// own), none named (a made read under `EXISTS`, a `DELETE` its ranges answer); not a column
/// in `nocase`, nor one a range does not fix. The `EXPLAIN` line in place of `columns:`, and no
/// row read by id or walked, but the lowest INTEGER's row, whose prefix gives no value.
#[test]
fn an_index_read_alone() {
    let (_c, _magoi, db) = setup_tables("sql_new_reads_alone");
    let mut tx = db.begin().unwrap();
    alone_table(&mut tx);
    let reference = Choices {
        new_reads: Some(NewReads::NONE),
        ..Choices::default()
    };
    let chosen = Choices::default();
    for (text, line, read) in [
        (
            "SELECT a FROM z WHERE a > 2",
            "rows: a from the index",
            (0, 0),
        ),
        (
            "SELECT a FROM z WHERE a < 2",
            "rows: a from the index",
            (1, 0),
        ),
        (
            "SELECT id FROM z WHERE id BETWEEN 3 AND 9",
            "rows: id from the index",
            (0, 0),
        ),
        (
            "SELECT n FROM z WHERE n = 'n1'",
            "rows: n from the index",
            (0, 0),
        ),
        (
            "SELECT b, a FROM z WHERE a IN (1, 2) AND b = 1",
            "rows: a, b from the index",
            (0, 0),
        ),
        ("SELECT m FROM z WHERE m = 'm1'", "columns: m", (10, 0)),
        (
            "SELECT b FROM z WHERE a = 1 AND b > 0",
            "columns: b",
            (5, 0),
        ),
        // The outer table scanned, each made read alone.
        (
            "SELECT id FROM z WHERE EXISTS (SELECT 1 FROM z AS y WHERE y.a = z.b)",
            "rows: none read",
            (0, 40),
        ),
    ] {
        let got = lines(&tx, text, &chosen);
        assert!(got.iter().any(|l| l == line), "{text}: {got:#?}");
        let want = query_with_choices(&mut tx, text, &reference);
        let (rows, was_read) = rows_read(&mut tx, text, &chosen);
        assert_eq!(rows.unwrap(), want, "{text}");
        assert_eq!(was_read, read, "{text}");
    }
    // A `DELETE` its ranges answer reads no row.
    let text = "DELETE FROM z WHERE a = 3";
    assert!(
        lines(&tx, text, &chosen)
            .iter()
            .any(|l| l == "rows: none read")
    );
    let (_, (read, walked)) = rows_read(&mut tx, text, &chosen);
    assert_eq!((read, walked), (0, 0));
    assert!(query(&mut tx, "SELECT id FROM z WHERE a = 3").is_empty());
    assert_eq!(
        query(&mut tx, "SELECT count(*) FROM z")[0][0],
        Value::Integer(33)
    );
    // With the read off, the rows read by id.
    let off = Choices {
        new_reads: Some(NewReads {
            alone: false,
            ..NewReads::ALL
        }),
        ..Choices::default()
    };
    let text = "SELECT a FROM z WHERE a > 2";
    assert!(lines(&tx, text, &off).iter().any(|l| l == "columns: a"));
    assert!(rows_read(&mut tx, text, &off).1.0 > 0);
}

/// Section 14's order with no `LIMIT`: keys an index read alone holds read in its order, its
/// reverse for `DESC`, with no sort and no row read; a scan's place taken by an index read
/// whole where no slot's row is read (the key's `id`), and not where one could be (`a`, which
/// may be NULL), nor where a column named is not given. The rows the reference's: rows of equal
/// keys read alone are equal in every column named, so that the index's order of ties shows in
/// no row.
#[test]
fn an_index_alone_in_its_order() {
    let (_c, _magoi, db) = setup_tables("sql_new_reads_alone_order");
    let mut tx = db.begin().unwrap();
    alone_table(&mut tx);
    let reference = Choices {
        new_reads: Some(NewReads::NONE),
        ..Choices::default()
    };
    let chosen = Choices::default();
    for (text, ids) in [
        ("SELECT a FROM z WHERE a > 1 ORDER BY a", "ids: index order"),
        (
            "SELECT a FROM z WHERE a > 1 ORDER BY a DESC",
            "ids: reverse index order",
        ),
        (
            "SELECT id FROM z ORDER BY id DESC",
            "ids: reverse index order",
        ),
    ] {
        let got = lines(&tx, text, &chosen);
        assert!(got.iter().any(|l| l == ids), "{text}: {got:#?}");
        assert!(
            !got.iter().any(|l| l.starts_with("sort")),
            "{text}: {got:#?}"
        );
        let want = query_with_choices(&mut tx, text, &reference);
        let (rows, read) = rows_read(&mut tx, text, &chosen);
        assert_eq!(rows.unwrap(), want, "{text}");
        assert_eq!(read, (0, 0), "{text}");
    }
    // Not where a slot's row could be read: sorted.
    let text = "SELECT a FROM z ORDER BY a";
    let got = lines(&tx, text, &chosen);
    assert!(got.iter().any(|l| l.starts_with("sort")), "{got:#?}");
    // Nor where a column named is not the index's: `b` under a range of `a`, sorted.
    let text = "SELECT a, b FROM z WHERE a >= 1 AND a <= 2 ORDER BY a";
    let got = lines(&tx, text, &chosen);
    assert!(got.iter().any(|l| l.starts_with("sort")), "{got:#?}");
}

/// Section 14's price: a read of an index alone costs its search, a slot a row and no row by
/// id, `by_id` times its rows (no more than the table) less than the same read with
/// `NewReads::alone` off.
#[test]
fn a_read_alone_costs() {
    use crate::sql::plan::choose::by_id;
    let (_c, _magoi, db) = setup_tables("sql_new_reads_alone_costs");
    let mut tx = db.begin().unwrap();
    alone_table(&mut tx);
    let text = "SELECT id FROM z WHERE id BETWEEN 3 AND 9";
    let off = Choices {
        new_reads: Some(NewReads {
            alone: false,
            ..NewReads::ALL
        }),
        ..Choices::default()
    };
    let (on, _) = cost_of(&tx, text, &Choices::default());
    let (whole, _) = cost_of(&tx, text, &off);
    let tuning = Choices::default().tuned();
    let saved = (by_id(tuning, 40.0) * 7.0).min(40.0);
    assert!((whole - on - saved).abs() < 1.0, "{whole} {on} {saved}");
}

/// Section 14's saving in a `SELECT DISTINCT`'s estimate (the review's second look, 2 December
/// 2026): a block that reads its rows through an index alone and keeps the distinct ones saves
/// their rows by id as the plain query does, so that its `DISTINCT` costs as much over the plain
/// query with the read alone as without it.
#[test]
fn a_distinct_read_alone_costs() {
    let (_c, _magoi, db) = setup_tables("sql_new_reads_alone_distinct");
    let mut tx = db.begin().unwrap();
    alone_table(&mut tx);
    let off = Choices {
        new_reads: Some(NewReads {
            alone: false,
            ..NewReads::ALL
        }),
        ..Choices::default()
    };
    let plain = "SELECT a FROM z WHERE a > 2";
    let distinct = "SELECT DISTINCT a FROM z WHERE a > 2";
    let got = lines(&tx, distinct, &Choices::default());
    assert!(
        got.iter().any(|l| l == "rows: a from the index"),
        "{got:#?}"
    );
    let (plain_on, _) = cost_of(&tx, plain, &Choices::default());
    let (distinct_on, _) = cost_of(&tx, distinct, &Choices::default());
    let (plain_off, _) = cost_of(&tx, plain, &off);
    let (distinct_off, _) = cost_of(&tx, distinct, &off);
    assert!(plain_on < plain_off, "{plain_on} {plain_off}");
    assert!(
        ((distinct_on - plain_on) - (distinct_off - plain_off)).abs() < 1e-6,
        "{distinct_on} {plain_on} {distinct_off} {plain_off}"
    );
}

/// Section 14's order with no `LIMIT` where the sort keys are not otherwise named (the review's
/// second look, 2 December 2026): read alone in its index's order the keys are dropped, so a key
/// the block names nowhere else is never read, and the index need not give it: `SELECT 1 ...
/// ORDER BY a` over `a` INTEGER that may be NULL, an index read whole with no row read, and `a`
/// fixed by a point of `z_ab` with its rows ordered by `b`, a range. No sort, no row read; the
/// rows the reference's.
#[test]
fn an_index_alone_in_the_order_of_keys_not_named() {
    let (_c, _magoi, db) = setup_tables("sql_new_reads_alone_keys");
    let mut tx = db.begin().unwrap();
    alone_table(&mut tx);
    let reference = Choices {
        new_reads: Some(NewReads::NONE),
        ..Choices::default()
    };
    for text in [
        "SELECT 1 FROM z ORDER BY a",
        "SELECT 1 FROM z ORDER BY a DESC",
        "SELECT a FROM z WHERE a = 1 AND b > 0 ORDER BY b",
    ] {
        let got = lines(&tx, text, &Choices::default());
        assert!(
            !got.iter().any(|l| l.starts_with("sort")),
            "{text}: {got:#?}"
        );
        let want = query_with_choices(&mut tx, text, &reference);
        let (rows, read) = rows_read(&mut tx, text, &Choices::default());
        assert_eq!(rows.unwrap(), want, "{text}");
        assert_eq!(read, (0, 0), "{text}: {got:#?}");
    }
}

/// Sections 9, 10 and 12 take an entry's value where its prefix gives it: an end of `a` with
/// nothing else named, a grouping by hops of `a` alone, and a skip's hops past `a`, each with
/// the margin off, read no row by id for a value but for a slot of all zeros (NULL and the
/// lowest INTEGER: the hops' two; the skip's rows themselves read by id); the rows the
/// reference's.
#[test]
fn ends_hops_and_skips_take_an_entrys_value() {
    let (_c, _magoi, db) = setup_tables("sql_new_reads_alone_entries");
    let mut tx = db.begin().unwrap();
    alone_table(&mut tx);
    let reference = Choices {
        new_reads: Some(NewReads::NONE),
        ..Choices::default()
    };
    for (text, by_id) in [
        ("SELECT max(a) FROM z", 0),
        ("SELECT min(a) FROM z WHERE a > 0", 0),
        ("SELECT a, count(*) FROM z GROUP BY a", 2),
        ("SELECT id FROM z WHERE b = 2", 15),
    ] {
        let want = query_with_choices(&mut tx, text, &reference);
        let (rows, (read, _)) = rows_read(&mut tx, text, &forced());
        assert_eq!(rows.unwrap(), want, "{text}");
        assert_eq!(read, by_id, "{text}");
    }
}

/// Section 10's hop of one key that reads no row, decided by the plan and read as priced (the
/// review of 2 December 2026): a `count` of a NOT NULL column names its column but reads it
/// apart, and a block naming every column of its table (`kv`, a key and a value NOT NULL, no
/// `id`) leaves the columns named unset; neither reads a hop's row by id, `z`'s two slots of
/// all zeros aside. With `NewReads::alone` off, each hop reads its row, one a group. The rows
/// the reference's.
#[test]
fn a_hop_reads_no_row_as_priced() {
    let (_c, _magoi, db) = setup_tables("sql_new_reads_hop_alone");
    let mut tx = db.begin().unwrap();
    alone_table(&mut tx);
    run(&mut tx, "CREATE TABLE kv (k INTEGER, v INTEGER NOT NULL)").unwrap();
    run(&mut tx, "CREATE INDEX kv_kv ON kv (k, v)").unwrap();
    let rows: Vec<String> = (1..=30).map(|i| format!("({}, {i})", i % 5)).collect();
    let text = format!("INSERT INTO kv VALUES {}", rows.join(", "));
    run(&mut tx, &text).unwrap();
    let reference = Choices {
        new_reads: Some(NewReads::NONE),
        ..Choices::default()
    };
    let off = Choices {
        new_reads: Some(NewReads {
            margin: false,
            alone: false,
            ..NewReads::ALL
        }),
        ..Choices::default()
    };
    for (text, alone, rows) in [
        ("SELECT a, count(b) FROM z GROUP BY a", 2, 7),
        ("SELECT k, count(v) FROM kv GROUP BY k", 0, 5),
    ] {
        let plan = plan_with(&tx, text, &forced());
        let Node::Query {
            group: Some(group), ..
        } = &plan.0
        else {
            panic!("{text}: {plan:?}");
        };
        assert!(
            group.hops.as_ref().is_some_and(|h| h.keyed_alone),
            "{text}: {plan:?}"
        );
        let want = query_with_choices(&mut tx, text, &reference);
        for (choices, by_id) in [(forced(), alone), (off.clone(), rows)] {
            let (got, (read, walked)) = rows_read(&mut tx, text, &choices);
            assert_eq!(got.unwrap(), want, "{text}");
            assert_eq!((read, walked), (by_id, 0), "{text}");
        }
    }
}

/// Section 7's batch: the margin off, a lookup kept by nothing, read a batch at a time.
pub(super) fn batched(on: bool) -> Choices {
    lookups(NewReads {
        margin: false,
        kept: false,
        batched: on,
        ..NewReads::ALL
    })
}

/// Section 7: 300 orders, their users 1 to 30 in turn, each looking up its user by `u`'s key.
/// Batched, the batches of 16, 32, 64, 128 and the 60 left read each user once a batch: 16 and
/// then 30 rows by id four times, where each order reads its user's row unbatched, 300; the
/// rows the reference's, in order, whichever. Its `EXPLAIN` line. A `LEFT JOIN` whose `ON` holds
/// a conjunct of `o` alone, evaluated for each row gathered before its lookup; a value known
/// from the outer row; and a budget of bytes too small for a batch's rows, each row then read
/// by its own lookup: the same rows.
#[test]
fn lookups_batched_give_todays_rows() {
    let (_c, _magoi, mut tx) = shop("sql_new_reads_batched");
    let text = "SELECT o.id, u.name FROM o JOIN u ON u.id = o.user_id";
    assert!(
        lines(&tx, text, &batched(true))
            .iter()
            .any(|l| l == "batched")
    );
    assert!(
        !lines(&tx, text, &batched(false))
            .iter()
            .any(|l| l == "batched")
    );
    let want = rows_read(&mut tx, text, &reference()).0;
    let (rows, read) = rows_read(&mut tx, text, &batched(true));
    assert_eq!((&rows, read), (&want, (16 + 30 * 4, 300)));
    let (rows, read) = rows_read(&mut tx, text, &batched(false));
    assert_eq!((&rows, read), (&want, (300, 300)));
    for text in [
        "SELECT o.id, u.name FROM o LEFT JOIN u ON u.id = o.user_id AND o.id > 150",
        "SELECT o.id, u.name FROM o JOIN u ON u.id = o.user_id + 1 WHERE u.k > 2",
        "SELECT o.id, u.name FROM o LEFT JOIN u ON u.id = o.user_id - 25 ORDER BY o.id DESC",
    ] {
        assert!(
            lines(&tx, text, &batched(true))
                .iter()
                .any(|l| l == "batched"),
            "{text}"
        );
        let want = rows_read(&mut tx, text, &reference()).0;
        assert_eq!(rows_read(&mut tx, text, &batched(true)).0, want, "{text}");
        let prepared = sql::prepare(text).unwrap();
        let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &batched(true)).unwrap();
        let small = exec::run_held(&mut tx, plan, Factor::Fixed(0), 2_000);
        assert_eq!(
            small
                .map(|r| r.rows().to_vec())
                .map_err(|e| format!("{e:?}")),
            want,
            "{text}"
        );
    }
}

/// Section 7's batch at a size a test sets in place of `BATCH_ROWS` (`choose::BATCH_ROWS_AT`,
/// part eight B's sweep, section 19): the 300 orders of [`lookups_batched_give_todays_rows`],
/// their users 1 to 30 in turn. At most 16 outer rows a batch, each batch's 16 users read once,
/// 300 rows by id; at most 32, the first batch's 16, then 30 a batch eight times and the 28
/// left, 284; the reference's rows, in order, each way.
#[test]
fn a_batch_of_the_size_a_test_sets() {
    use crate::sql::plan::choose::BATCH_ROWS_AT;
    let (_c, _magoi, mut tx) = shop("sql_new_reads_batch_rows");
    let text = "SELECT o.id, u.name FROM o JOIN u ON u.id = o.user_id";
    let want = rows_read(&mut tx, text, &reference()).0;
    for (rows, by_id) in [(16, 300), (32, 16 + 30 * 8 + 28)] {
        let was = BATCH_ROWS_AT.with(|r| r.replace(Some(rows)));
        let (got, read) = rows_read(&mut tx, text, &batched(true));
        BATCH_ROWS_AT.with(|r| r.set(was));
        assert_eq!((&got, read), (&want, (by_id, 300)), "{rows} rows a batch");
    }
}

/// Section 7's reads ahead: a batch gathers outer rows the loops may never reach, and an error
/// met there waits for the loops to come to it. Under `LIMIT 1` with no sort key, an `EXISTS`
/// and a scalar subquery, a later outer row that fails in a conjunct of the table before, in
/// the lookup's value, and in a `LEFT JOIN`'s conjunct of the outer table alone: the rows the
/// reference gives, and no error. Where the loops reach it, the reference's error.
#[test]
fn a_batch_reads_ahead_and_fails_nothing_that_runs() {
    let (_c, _magoi, mut tx) = shop("sql_new_reads_batch_ahead");
    for (text, plain) in [
        (
            "SELECT o.id, u.name FROM o JOIN u ON u.id = o.user_id WHERE 10 / (5 - o.id) > 0 \
             LIMIT 1",
            true,
        ),
        (
            "SELECT o.id, u.name FROM o JOIN u ON u.id = 150 / (6 - o.id) LIMIT 1",
            true,
        ),
        (
            "SELECT o.id, u.name FROM o LEFT JOIN u ON u.id = o.user_id \
             AND 10 / (5 - o.id) > 0 LIMIT 1",
            true,
        ),
        (
            "SELECT id FROM e WHERE EXISTS (SELECT 1 FROM o JOIN u ON u.id = o.user_id \
             WHERE 10 / (5 - o.id) > 0) OR id IS NULL",
            false,
        ),
        (
            "SELECT w.id, (SELECT u.name FROM o JOIN u ON u.id = o.user_id \
             WHERE 10 / (5 - o.id) > 0 LIMIT 1) FROM u AS w WHERE w.id = 1",
            false,
        ),
    ] {
        if plain {
            assert!(
                lines(&tx, text, &batched(true))
                    .iter()
                    .any(|l| l == "batched"),
                "{text}"
            );
        }
        let want = rows_read(&mut tx, text, &reference()).0;
        assert!(want.is_ok(), "{text}: {want:?}");
        assert_eq!(rows_read(&mut tx, text, &batched(true)).0, want, "{text}");
    }
    let text = "SELECT o.id, u.name FROM o JOIN u ON u.id = o.user_id WHERE 10 / (5 - o.id) > 0";
    let want = rows_read(&mut tx, text, &reference()).0;
    assert!(want.is_err(), "{want:?}");
    assert_eq!(rows_read(&mut tx, text, &batched(true)).0, want);
}

/// Section 7's heuristic, the lengths given: a lookup batched where its table has
/// `BATCH_LENGTH` rows and `BATCH_FIRST` outer rows are expected to reach it; not one row
/// short, not with 15 outer rows, not with `NewReads::batch_length` off nor the read off, and
/// not where it is kept by its values (section 6 wins), which it is only where they are
/// analysed (gate 1's decision): on values guessed it is batched.
#[test]
fn a_lookup_batched_past_its_length() {
    use crate::sql::plan::choose::{BATCH_FIRST, BATCH_LENGTH};
    let (_c, _magoi, mut tx) = shop("sql_new_reads_batch_length");
    run(&mut tx, "ANALYZE o").unwrap();
    let text = "SELECT o.id, u.name FROM o JOIN u ON u.id = o.user_id";
    let batched_by = |lengths: Vec<u64>, new_reads: NewReads, statistics: Analysed| {
        let choices = Choices {
            reads: Reads::Lookups,
            lengths: Some(lengths),
            statistics: Some(statistics),
            ..written(new_reads)
        };
        lines(&tx, text, &choices).iter().any(|l| l == "batched")
    };
    let batched = |lengths, new_reads| batched_by(lengths, new_reads, Analysed::Ignored);
    let unkept = NewReads {
        kept: false,
        ..NewReads::ALL
    };
    let first = BATCH_FIRST as u64;
    assert!(batched(vec![300, BATCH_LENGTH], unkept));
    assert!(batched(vec![first, BATCH_LENGTH], unkept));
    assert!(!batched(vec![300, BATCH_LENGTH - 1], unkept));
    assert!(!batched(vec![first - 1, BATCH_LENGTH], unkept));
    let off = NewReads {
        batch_length: false,
        ..unkept
    };
    assert!(!batched(vec![300, BATCH_LENGTH], off));
    let off = NewReads {
        batched: false,
        ..unkept
    };
    assert!(!batched(vec![300, BATCH_LENGTH], off));
    assert!(batched(vec![300, BATCH_LENGTH], NewReads::ALL), "guessed");
    assert!(!batched_by(
        vec![300, BATCH_LENGTH],
        NewReads::ALL,
        Analysed::Read
    ));
}

/// Section 7 and gate 2: a lookup batched only where it finds about one row a value, by a unique
/// index's whole key, or where the statistics say `BATCH_ONE_ROW` rows a value or fewer. `q` of
/// 4,000 rows, `k` the id (its index not unique, a row a value) and `j` the id modulo 100 (40 rows
/// a value), the lengths given, each lookup reading its rows: on values guessed neither batched,
/// analysed `k`'s and not `j`'s; by `q`'s key, batched on values guessed.
#[test]
fn a_lookup_batched_where_it_finds_one_row() {
    use crate::sql::plan::choose::{BATCH_FIRST, BATCH_LENGTH};
    let (_c, _magoi, mut tx) = shop("sql_new_reads_batch_one_row");
    run(
        &mut tx,
        "CREATE TABLE q (id INTEGER PRIMARY KEY, k INTEGER, j INTEGER)",
    )
    .unwrap();
    run(&mut tx, "CREATE INDEX q_k ON q (k)").unwrap();
    run(&mut tx, "CREATE INDEX q_j ON q (j)").unwrap();
    let rows: Vec<String> = (1..=4_000)
        .map(|i| format!("({i}, {i}, {})", i % 100))
        .collect();
    run(
        &mut tx,
        &format!("INSERT INTO q VALUES {}", rows.join(", ")),
    )
    .unwrap();
    run(&mut tx, "ANALYZE q").unwrap();
    let batched = |on: &str, statistics: Analysed| {
        let choices = Choices {
            reads: Reads::Lookups,
            lengths: Some(vec![BATCH_FIRST as u64, BATCH_LENGTH]),
            statistics: Some(statistics),
            ..written(NewReads {
                kept: false,
                ..NewReads::ALL
            })
        };
        let text = format!("SELECT o.id, q.k, q.j FROM o JOIN q ON {on}");
        lines(&tx, &text, &choices).iter().any(|l| l == "batched")
    };
    assert!(!batched("q.k = o.id", Analysed::Ignored));
    assert!(!batched("q.j = o.id", Analysed::Ignored));
    assert!(batched("q.k = o.id", Analysed::Read));
    assert!(!batched("q.j = o.id", Analysed::Read));
    assert!(batched("q.id = o.id", Analysed::Ignored));
}

/// Section 7 and gate 1: a lookup whose values, analysed, pass `KEPT_LOOKUPS` (4,000 outer rows
/// of 2,000 values, two each) and that would be batched is not kept but batched: no `kept by:`
/// line, and its estimate priced not kept; within it (1,000 values) it stays kept and is not
/// batched. The lengths given, `u` `BATCH_LENGTH` rows.
#[test]
fn a_kept_lookup_past_its_bound_batched() {
    use crate::sql::plan::choose::BATCH_LENGTH;
    let (_c, _magoi, mut tx) = shop("sql_new_reads_kept_batched");
    run(
        &mut tx,
        "CREATE TABLE q (id INTEGER PRIMARY KEY, k INTEGER, j INTEGER)",
    )
    .unwrap();
    run(&mut tx, "CREATE INDEX q_k ON q (k)").unwrap();
    run(&mut tx, "CREATE INDEX q_j ON q (j)").unwrap();
    let rows: Vec<String> = (1..=4_000)
        .map(|i| format!("({i}, {}, {})", i % 2_000 + 1, i % 1_000 + 1))
        .collect();
    run(
        &mut tx,
        &format!("INSERT INTO q VALUES {}", rows.join(", ")),
    )
    .unwrap();
    run(&mut tx, "ANALYZE q").unwrap();
    let choices = Choices {
        reads: Reads::Lookups,
        lengths: Some(vec![4_000, BATCH_LENGTH]),
        statistics: Some(Analysed::Read),
        ..written(NewReads::ALL)
    };
    let got = lines(
        &tx,
        "SELECT q.id, u.name FROM q JOIN u ON u.id = q.k",
        &choices,
    );
    assert!(got.iter().any(|l| l == "batched"), "{got:#?}");
    assert!(!got.iter().any(|l| l.starts_with("kept by")), "{got:#?}");
    let estimated = plan_with(
        &tx,
        "EXPLAIN ESTIMATE SELECT q.id, u.name FROM q JOIN u ON u.id = q.k",
        &choices,
    )
    .to_string();
    assert!(!estimated.contains("looked up for"), "{estimated}");
    let got = lines(
        &tx,
        "SELECT q.id, u.name FROM q JOIN u ON u.id = q.j",
        &choices,
    );
    assert!(got.iter().any(|l| l == "kept by: q.j"), "{got:#?}");
    assert!(!got.iter().any(|l| l == "batched"), "{got:#?}");
}

/// Section 7's one batch a join: of two lookups, each by its key (one row a value, gate 2), the
/// first worth batching, the lengths given: `u`'s 30 rows not, `e`'s `BATCH_LENGTH` rows batched
/// behind it; and, both short, neither.
#[test]
fn the_first_lookup_worth_batching() {
    use crate::sql::plan::choose::BATCH_LENGTH;
    let (_c, _magoi, tx) = shop("sql_new_reads_batch_first");
    let text = "SELECT o.id, u.name, e.note FROM o JOIN u ON u.id = o.user_id \
                JOIN e ON e.id = o.id";
    let batched = |lengths: Vec<u64>| {
        let choices = Choices {
            reads: Reads::Lookups,
            lengths: Some(lengths),
            ..written(NewReads {
                kept: false,
                ..NewReads::ALL
            })
        };
        let plan = plan_with(&tx, text, &choices);
        let Node::Join { steps, .. } = &plan.0 else {
            panic!("{plan:?}");
        };
        (steps.iter())
            .map(|s| matches!(&s.read, Reading::Lookup { looking, .. } if looking.batch))
            .collect::<Vec<_>>()
    };
    assert_eq!(batched(vec![300, 30, BATCH_LENGTH]), [false, false, true]);
    assert_eq!(
        batched(vec![300, BATCH_LENGTH, BATCH_LENGTH]),
        [false, true, false]
    );
    assert_eq!(batched(vec![300, 30, 30]), [false, false, false]);
}

/// Section 7's batch where an outer row's ranges come to a scan: a lookup value that fails for
/// the sixth order gives no range, and the lookup holds its table and tries its rows, where the
/// conjunct fails as it does in the reference.
#[test]
fn a_batch_row_served_by_a_scan() {
    let (_c, _magoi, mut tx) = shop("sql_new_reads_batch_scan");
    let text = "SELECT o.id, u.name FROM o JOIN u ON u.id = 150 / (6 - o.id)";
    assert!(
        lines(&tx, text, &batched(true))
            .iter()
            .any(|l| l == "batched")
    );
    let want = rows_read(&mut tx, text, &reference()).0;
    assert!(want.is_err(), "{want:?}");
    assert_eq!(rows_read(&mut tx, text, &batched(true)).0, want);
    // Where the sixth order never reaches the lookup, its rows.
    let text = "SELECT o.id, u.name FROM o JOIN u ON u.id = 150 / (6 - o.id) WHERE o.id <> 6";
    let want = rows_read(&mut tx, text, &reference()).0;
    assert!(want.is_ok(), "{want:?}");
    assert_eq!(rows_read(&mut tx, text, &batched(true)).0, want);
}

/// `EXPLAIN` of a join's reads in place of an index's (the review of 2 December 2026): a
/// fallback's scan of a table the loops read alone through an index reads its rows, so that it
/// writes `columns:`, not `rows: ... from the index`; and a held step read past a first column
/// writes its budget and the scan it gives up onto, as a first step's does. The rows the
/// reference's.
#[test]
fn a_joins_fallback_and_skip_explained() {
    let (_c, _magoi, db) = setup_tables("sql_new_reads_join_explained");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)",
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER, at INTEGER)",
        "CREATE INDEX orders_user ON orders (user_id, at)",
        "INSERT INTO users VALUES (1, 'a'), (2, 'b'), (3, 'c'), (4, 'd'), (5, 'e'), (6, 'f'), \
         (7, 'g'), (8, 'h')",
        "INSERT INTO users SELECT id + 8, name FROM users",
        "INSERT INTO users SELECT id + 16, name FROM users",
        "INSERT INTO users SELECT id + 32, name FROM users",
        "INSERT INTO orders SELECT u.id * 100 + k.id, u.id, k.id * 10 FROM users u, users k \
         WHERE k.id <= 10",
        "CREATE TABLE x (id INTEGER PRIMARY KEY, k INTEGER)",
        "INSERT INTO x VALUES (1, 1), (2, 2), (3, 3)",
        "CREATE TABLE one (id INTEGER PRIMARY KEY, s INTEGER, at INTEGER, z INTEGER)",
        "CREATE INDEX one_s ON one (s, at, z)",
    ] {
        run(&mut tx, text).unwrap();
    }
    let rows: Vec<String> = (1..=2000)
        .map(|i| format!("({i}, 1, {}, {})", i % 400, i % 7))
        .collect();
    let text = format!("INSERT INTO one VALUES {}", rows.join(", "));
    run(&mut tx, &text).unwrap();
    // The loops in `orders_user`'s order, `o` read alone; its fallback scans `o`.
    let text = "SELECT u.name, o.user_id FROM users u JOIN orders o ON o.user_id = u.id \
                ORDER BY u.id LIMIT 3";
    let got = lines(&tx, text, &Choices::default());
    let at = |line: &str| got.iter().position(|l| l == line);
    let (Some(fallback), Some(main)) = (at("scan orders AS o"), at("search orders AS o")) else {
        panic!("{got:#?}");
    };
    assert!(fallback < main, "{got:#?}");
    assert_eq!(got[fallback + 1], "columns: user_id", "{got:#?}");
    assert!(
        got[main..]
            .iter()
            .any(|l| l == "rows: user_id from the index"),
        "{got:#?}"
    );
    // `one` held after `x`, past `s`, on trial.
    let skip = "SELECT x.id, one.id FROM x CROSS JOIN one WHERE one.at = 20 AND one.z = 3";
    let got = lines(&tx, skip, &Choices::default());
    let held = got.iter().position(|l| l == "hold one");
    let gives_up = (got.iter()).position(|l| {
        l.starts_with("gives up after: ") && l.ends_with(" values of s, then: a scan")
    });
    assert!(held.zip(gives_up).is_some_and(|(h, g)| h < g), "{got:#?}");
    // Its budget the one-table read's: the scan it spends a share of weighed with its filter
    // there and in a join alike (`numbers::picks`' `weigh`).
    let alone = lines(
        &tx,
        "SELECT id FROM one WHERE at = 20 AND z = 3",
        &Choices::default(),
    );
    let budget = |got: &[String]| {
        got.iter()
            .find(|l| l.starts_with("gives up after: "))
            .cloned()
    };
    assert_eq!(budget(&got), budget(&alone), "{got:#?} {alone:#?}");
    for text in [text, skip] {
        let want = query_with_choices(&mut tx, text, &reference());
        assert_eq!(
            query_with_choices(&mut tx, text, &Choices::default()),
            want,
            "{text}"
        );
    }
}

/// Section 5's lookup with no stem, its table scanned and held once (the review of 2 December
/// 2026): kept by its values, it gathers nothing for its key, since its rows are held whole, so
/// that no outer row is answered from rows kept; the rows the reference's.
#[test]
fn a_scan_held_is_not_kept_again() {
    let (_c, _magoi, mut tx) = shop("sql_new_reads_scan_held_kept");
    let text = "SELECT a.id, b.id FROM o a JOIN o b ON b.note LIKE concat('%', a.note) \
                WHERE a.id <= 60";
    let kept = lookups(NewReads {
        margin: false,
        ..NewReads::ALL
    });
    let got = lines(&tx, text, &kept);
    assert!(got.iter().any(|l| l.starts_with("kept by: ")), "{got:#?}");
    let (want, _) = rows_read(&mut tx, text, &reference());
    assert!(want.as_ref().is_ok_and(|w| !w.is_empty()), "{want:?}");
    exec::note::kept_lookups();
    let (rows, _) = rows_read(&mut tx, text, &kept);
    assert_eq!(rows, want);
    assert_eq!(exec::note::kept_lookups(), 0);
}

/// Section 6's values of an expression known from the outer row (the review of 2 December
/// 2026): a lookup is priced by every outer column its values read, each once, an expression's
/// as a bare column's: `o.user_id + 0`, 30 values for 300 outer rows, kept; `o.user_id` beside
/// `concat('n', CAST(o.id AS TEXT))`, 300 values, not kept, where the bare column's 30 alone
/// priced it kept. The rows the reference's.
#[test]
fn a_kept_lookup_of_an_expression_costs() {
    let (_c, _magoi, mut tx) = shop("sql_new_reads_kept_expression");
    run(&mut tx, "CREATE INDEX u_kname ON u (k, name)").unwrap();
    run(&mut tx, "ANALYZE o").unwrap();
    let choices = Choices {
        reads: Reads::Lookups,
        lengths: Some(vec![300, 30]),
        statistics: Some(Analysed::Read),
        ..written(NewReads::ALL)
    };
    for (text, values) in [
        (
            "SELECT o.id, u.name FROM o JOIN u ON u.id = o.user_id + 0",
            Some(30.0),
        ),
        (
            "SELECT o.id, u.name FROM o JOIN u ON u.k = o.user_id \
             AND u.name = concat('n', CAST(o.id AS TEXT))",
            None,
        ),
    ] {
        let plan = plan_with(&tx, &format!("EXPLAIN ESTIMATE {text}"), &choices);
        check_text(&plan);
        let Node::Join { steps, .. } = &plan.0 else {
            panic!("{plan:?}");
        };
        assert!(
            matches!(steps[1].read, Reading::Lookup { .. }),
            "{text}: {plan}"
        );
        assert_eq!(steps[1].estimate.values, values, "{text}: {plan}");
        let want = query_with_choices(&mut tx, text, &reference());
        assert_eq!(query_with_choices(&mut tx, text, &choices), want, "{text}");
    }
}

/// Section 11 at a join's table weighed as at one table's (the review of 2 December 2026): the
/// scan an `OR` stands against pays its filter, as the `OR`'s read does, so that beside a costly
/// conjunct (a correlated subquery for each row the read keeps) the `OR` of 1,000 rows of 2,000,
/// analysed, is taken in a join as alone, where weighed against a bare scan it was not. The rows
/// the reference's.
#[test]
fn an_or_at_a_joins_table_weighed_with_its_filter() {
    let (_c, _magoi, db) = setup_tables("sql_new_reads_or_filtered");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE x (id INTEGER PRIMARY KEY, k INTEGER)",
        "INSERT INTO x VALUES (1, 1), (2, 2), (3, 3)",
        "CREATE TABLE m (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER)",
        "CREATE INDEX m_a ON m (a)",
        "CREATE INDEX m_b ON m (b)",
    ] {
        run(&mut tx, text).unwrap();
    }
    let rows: Vec<String> = (1..=2000)
        .map(|i| format!("({i}, {}, {})", i % 4, (i / 4) % 4))
        .collect();
    let text = format!("INSERT INTO m VALUES {}", rows.join(", "));
    run(&mut tx, &text).unwrap();
    run(&mut tx, "ANALYZE m").unwrap();
    let choices = Choices {
        statistics: Some(Analysed::Read),
        ..written(NewReads::ALL)
    };
    let filter = "(m.a = 1 OR m.b = 2) AND (SELECT count(*) FROM x WHERE x.k = m.id) = 0";
    let alone = lines(&tx, &format!("SELECT m.id FROM m WHERE {filter}"), &choices);
    assert!(alone.iter().any(|l| l == "any of:"), "{alone:#?}");
    let text = format!("SELECT x.id, m.id FROM x CROSS JOIN m WHERE {filter}");
    let got = lines(&tx, &text, &choices);
    let held = got.iter().position(|l| l == "hold m");
    let merged = got.iter().position(|l| l == "any of:");
    assert!(held.zip(merged).is_some_and(|(h, m)| h < m), "{got:#?}");
    let want = query_with_choices(&mut tx, &text, &reference());
    assert_eq!(query_with_choices(&mut tx, &text, &choices), want);
}
