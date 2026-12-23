//! Stage 6's rule widened by statistics (`docs/sql-heuristics-plan.md`, section 8), by
//! hand: (a) an aggregate, an `IN` and a `NOT IN` an index answers the correlation of, made
//! a set where its tries and its one read cost less than the runs by the statistics of the
//! subquery's table, either side of the inequality, each form's bound, `n` under a window,
//! a grown table, a subquery of two tables, not analysed as before; (b) an `EXISTS` whose
//! outer columns are no key but have `MANY_VALUES` values, at it and one below, a key, not
//! analysed, a grown table's values as analysed; what a plan reads; each set's rows against
//! the reference at three factors; and gate 1 of `docs/sql-new-reads-plan.md`'s weighing with
//! the set keyed (the rest pinned to the rule as it was). The costs are worked out from the
//! prices: a search of an INTEGER key 11 up to 1,000 rows, 17 at 3,000, a row by id 10, `TRY`
//! 0.3.

use super::support::{Sim, check_text, plan_with, rows_with, run, setup_tables};
use crate::model::tables::{Statistics, Tx, Value};
use crate::sql::exec::note::{self, RULES, Rule};
use crate::sql::exec::{HOLD_BYTES, WALK_FACTOR};
use crate::sql::plan::{Analysed, Choices, NewReads, Reads, Tuning, Weigh};

/// `u` (100 rows: `id`, `g` = `id % 2`, NOT NULL); `o` (1,000 rows, `uid` = `i % 100 + 1`,
/// 100 values, an index on it); `q` (1,000 rows, `uid` = `i`, every value, an index on it);
/// `oa` and `ob` (3,000 rows, `uid` = `i % 100 + 1`, `v` = `i % 2` NOT NULL, an index on `uid`, and
/// on `v` for `oa` alone); `n` (100 rows, `g` = `i % 2`, no index on `g`). Analysed where
/// `analysed`.
fn tables(name: &str, analysed: bool) -> (impl Sized, impl Sized, Tx<Sim>) {
    let (c, engine, db) = setup_tables(name);
    let mut tx = db.begin().unwrap();
    let rows = |n: u64, f: &dyn Fn(u64) -> String| -> String {
        (1..=n).map(f).collect::<Vec<_>>().join(", ")
    };
    for text in [
        "CREATE TABLE u (id INTEGER PRIMARY KEY, g INTEGER NOT NULL)".to_string(),
        "CREATE INDEX u_g ON u (g)".to_string(),
        format!(
            "INSERT INTO u VALUES {}",
            rows(100, &|i| format!("({i}, {})", i % 2))
        ),
        "CREATE TABLE o (id INTEGER PRIMARY KEY, uid INTEGER, v INTEGER)".to_string(),
        "CREATE INDEX o_uid ON o (uid)".to_string(),
        format!(
            "INSERT INTO o VALUES {}",
            rows(1_000, &|i| format!("({i}, {}, {})", i % 100 + 1, i % 2))
        ),
        "CREATE TABLE q (id INTEGER PRIMARY KEY, uid INTEGER, v INTEGER)".to_string(),
        "CREATE INDEX q_uid ON q (uid)".to_string(),
        format!(
            "INSERT INTO q VALUES {}",
            rows(1_000, &|i| format!("({i}, {i}, {})", i % 2))
        ),
        "CREATE TABLE oa (id INTEGER PRIMARY KEY, uid INTEGER, v INTEGER NOT NULL)".to_string(),
        "CREATE INDEX oa_uid ON oa (uid)".to_string(),
        "CREATE INDEX oa_v ON oa (v)".to_string(),
        format!(
            "INSERT INTO oa VALUES {}",
            rows(3_000, &|i| format!("({i}, {}, {})", i % 100 + 1, i % 2))
        ),
        "CREATE TABLE ob (id INTEGER PRIMARY KEY, uid INTEGER, v INTEGER NOT NULL)".to_string(),
        "CREATE INDEX ob_uid ON ob (uid)".to_string(),
        "INSERT INTO ob SELECT * FROM oa".to_string(),
        "CREATE TABLE n (id INTEGER PRIMARY KEY, g INTEGER)".to_string(),
        format!(
            "INSERT INTO n VALUES {}",
            rows(100, &|i| format!("({i}, {})", i % 2))
        ),
    ] {
        run(&mut tx, &text).unwrap();
    }
    if analysed {
        run(&mut tx, "ANALYZE").unwrap();
    }
    (c, engine, tx)
}

/// The default choices, stage 6's rule as the heuristics plan left it: not weighed with the
/// set keyed (`NewReads::rule_keyed`, gate 1 of `docs/sql-new-reads-plan.md`), whose prices
/// these tests work out by hand.
fn as_it_was() -> Choices {
    Choices {
        new_reads: Some(NewReads {
            rule_keyed: false,
            ..NewReads::ALL
        }),
        ..Choices::default()
    }
}

/// Section 8 off, every other section on.
fn off() -> Choices {
    Choices {
        tuning: Some(Tuning {
            subjoins: false,
            ..Tuning::ALL
        }),
        ..as_it_was()
    }
}

/// Whether `text` planned by `choices` makes a set of a subquery, its text checked.
fn made_set(tx: &Tx<Sim>, text: &str, choices: &Choices) -> bool {
    note::rules();
    let plan = plan_with(tx, text, choices);
    let fired: [u64; RULES] = note::rules();
    check_text(&plan);
    [Rule::SubSet, Rule::SubAnti, Rule::SubGrouped]
        .iter()
        .any(|r| fired[*r as usize] > 0)
}

/// `rows` sorted.
fn sorted(mut rows: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    rows.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
    rows
}

/// `text` under `choices` gives the reference's rows, as a set, at three factors.
fn same_rows(tx: &mut Tx<Sim>, text: &str, choices: &Choices) {
    let reference = Choices {
        reads: Reads::Held,
        ..as_it_was()
    };
    let want = sorted(rows_with(tx, text, &reference, WALK_FACTOR, HOLD_BYTES).unwrap());
    for factor in [0, WALK_FACTOR, u64::MAX] {
        let got = rows_with(tx, text, choices, factor, HOLD_BYTES).unwrap();
        assert_eq!(sorted(got), want, "{text} at {factor}");
    }
}

/// (a), an aggregate: `o`'s 100 values of `uid` analysed make a set of 100 rows, `100 *
/// 0.3 + 2 * 1,000 / 100` (its read counted twice for its making, `SET_MAKING`), 50,
/// against a run's search and its 10 rows by id, 11 + 100: taken; `q`'s 1,000 values, 300 +
/// 20 against 11 + 10: the runs. Not analysed, or with the section off, the runs, as before.
/// Under `LIMIT 24` the items are made for 24 rows, `30 + 83`, the runs; under `LIMIT 25`,
/// `30 + 80`, the set.
/// (A block of one table with sort keys and a window is no candidate: the subquery joins
/// plan's section 4.)
#[test]
fn an_aggregate_where_an_index_answers() {
    let chosen = as_it_was();
    let text = "SELECT u.id, (SELECT count(*) FROM o WHERE o.uid = u.id) FROM u";
    let (_c, _magoi, tx) = tables("sql_widened_plain", false);
    assert!(!made_set(&tx, text, &chosen));
    let (_c, _magoi, mut tx) = tables("sql_widened_aggregate", true);
    assert!(made_set(&tx, text, &chosen));
    assert!(!made_set(&tx, text, &off()));
    same_rows(&mut tx, text, &chosen);
    let every = "SELECT u.id, (SELECT count(*) FROM q WHERE q.uid = u.id) FROM u";
    assert!(!made_set(&tx, every, &chosen));
    let below = format!("{text} LIMIT 24");
    assert!(!made_set(&tx, &below, &chosen));
    let at = format!("{text} LIMIT 25");
    assert!(made_set(&tx, &at, &chosen));
    same_rows(&mut tx, &at, &chosen);
    // A subquery of two tables: no statistics of one bound its set.
    let joined = "SELECT u.id, (SELECT count(*) FROM o JOIN q ON q.id = o.id \
                  WHERE o.uid = u.id) FROM u";
    assert!(!made_set(&tx, joined, &chosen));
}

/// (a), an `IN` and a `NOT IN`: on `oa`, whose item `v` an index starts with (2 values), the
/// set is bounded by 100 times 2, 200, `60 + 6,000 / n` against a run's 17 + 30 rows by
/// id, 317: taken; on `ob`, no index on `v`, by its 3,000 rows, 900 and more: the runs. A
/// window with no sort key cuts `n` (`LIMIT 1`: the runs), its offset among it (`LIMIT 1
/// OFFSET 50`: the set), and a `SELECT DISTINCT`'s window cuts nothing (the set).
#[test]
fn an_in_bounded_by_its_items_values() {
    let chosen = as_it_was();
    let (_c, _magoi, mut tx) = tables("sql_widened_in", true);
    for form in ["IN", "NOT IN"] {
        let text = |t: &str| {
            format!(
                "SELECT u.id FROM u WHERE u.g {form} (SELECT {t}.v FROM {t} WHERE {t}.uid = u.id)"
            )
        };
        assert!(made_set(&tx, &text("oa"), &chosen), "{form}");
        same_rows(&mut tx, &text("oa"), &chosen);
        assert!(!made_set(&tx, &text("oa"), &off()), "{form}");
        assert!(!made_set(&tx, &text("ob"), &chosen), "{form}");
    }
    let text = "SELECT u.g FROM u WHERE u.g IN (SELECT oa.v FROM oa WHERE oa.uid = u.id)";
    assert!(!made_set(&tx, &format!("{text} LIMIT 1"), &chosen));
    assert!(made_set(&tx, &format!("{text} LIMIT 1 OFFSET 50"), &chosen));
    let distinct = text.replace("SELECT u.g", "SELECT DISTINCT u.g");
    assert!(made_set(&tx, &format!("{distinct} LIMIT 1"), &chosen));
    same_rows(&mut tx, &format!("{distinct} LIMIT 1"), &chosen);
}

/// (a) on a table grown since its analysis: `og` analysed at 1,000 rows of 100 values of
/// `uid`, then grown to 5,000. Its set is taken to have grown with it, 500 rows, and its
/// run to read the rows a value as analysed, 10: `150 + 100` against a search of 20 and 100,
/// the runs; before it grew, `30 + 20` against 111, the set. With the live length in place
/// of the rows analysed, a run would read 50 rows a value and the set be taken.
#[test]
fn a_grown_table() {
    let chosen = as_it_was();
    let (_c, _magoi, mut tx) = tables("sql_widened_grown", false);
    let rows: Vec<String> = (1..=1_000)
        .map(|i| format!("({i}, {})", i % 100 + 1))
        .collect();
    for text in [
        "CREATE TABLE og (id INTEGER PRIMARY KEY, uid INTEGER)".to_string(),
        "CREATE INDEX og_uid ON og (uid)".to_string(),
        format!("INSERT INTO og VALUES {}", rows.join(", ")),
        "ANALYZE".to_string(),
    ] {
        run(&mut tx, &text).unwrap();
    }
    let text = "SELECT u.id, (SELECT count(*) FROM og WHERE og.uid = u.id) FROM u";
    assert!(made_set(&tx, text, &chosen));
    for k in [1_000, 2_000] {
        run(
            &mut tx,
            &format!("INSERT INTO og SELECT id + {k}, uid FROM og WHERE id <= {k}"),
        )
        .unwrap();
    }
    run(
        &mut tx,
        "INSERT INTO og SELECT id + 4000, uid FROM og WHERE id <= 1000",
    )
    .unwrap();
    assert_eq!(
        super::support::query(&mut tx, "SELECT count(*) FROM og"),
        [[Value::Integer(5_000)]]
    );
    assert!(!made_set(&tx, text, &chosen));
}

/// (b): an `EXISTS` on `n`, no index answering it, whose outer column `u.g` is no key, `u`
/// given 10,000 rows: taken where `u_g` has `MANY_VALUES` (1,024, `KEPT_RUNS`) values or more by its
/// statistics, and not one below, nor not analysed, nor where `u` has grown from 1,000 rows
/// of 10 values to 1,000,000 (the values as analysed, not the 10,000 a grown table is taken
/// to have), nor
/// with the section off; a `NOT EXISTS` the same.
#[test]
fn exists_whose_outer_columns_have_many_values() {
    let (_c, _magoi, mut tx) = tables("sql_widened_exists", false);
    let grown = |length: u64, rows: u64, values: u64| Choices {
        lengths: Some(vec![length]),
        weigh: Some(Weigh::Rule),
        tuning: Some(Tuning::ALL),
        statistics: Some(Analysed::Given(vec![Some(Statistics::given(
            rows,
            &[("u_pkey", &[rows]), ("u_g", &[values])],
        ))])),
        ..as_it_was()
    };
    let with = |rows: u64, values: u64| grown(10_000, rows, values);
    for form in ["EXISTS", "NOT EXISTS"] {
        let text = format!("SELECT u.id FROM u WHERE {form} (SELECT 1 FROM n WHERE n.g = u.g)");
        assert!(made_set(&tx, &text, &with(10_000, 5_000)), "{form}");
        assert!(made_set(&tx, &text, &with(10_000, 1_024)), "{form}");
        assert!(!made_set(&tx, &text, &with(10_000, 1_023)), "{form}");
        // Grown a thousandfold: 10 values as analysed, where a grown table is taken to have
        // 10,000.
        assert!(
            !made_set(&tx, &text, &grown(1_000_000, 1_000, 10)),
            "{form}"
        );
        let ignored = Choices {
            statistics: Some(Analysed::Ignored),
            ..with(10_000, 5_000)
        };
        assert!(!made_set(&tx, &text, &ignored), "{form}");
        let off = Choices {
            tuning: Some(Tuning {
                subjoins: false,
                ..Tuning::ALL
            }),
            ..with(10_000, 5_000)
        };
        assert!(!made_set(&tx, &text, &off), "{form}");
        same_rows(&mut tx, &text, &with(10_000, 5_000));
    }
    // An `EXISTS` under a `LIMIT` with no sort key, whose runs stop early: the runs.
    let limited = "SELECT u.id FROM u WHERE EXISTS (SELECT 1 FROM n WHERE n.g = u.g) LIMIT 3";
    assert!(!made_set(&tx, limited, &with(10_000, 5_000)));
}

/// (a) where a key is past the index's `k` columns, or an equality is in a collation other
/// than its column's (the review's): the set is bounded by those columns' values only where
/// every key is among them in its column's collation, and a key past them by its own
/// values. On `ob` (an index on `uid` alone) an aggregate correlated by `uid` and `v`: its
/// `v` has no index of its own, so the set is `L`, 3,000 rows, `900 + 60` against 317, the
/// runs, where `uid`'s 100 values alone would take it (`30 + 60`); on `oa`, `v` bounded by
/// `oa_v`'s 2 values, 200 rows, `60 + 60`, the set. An `IN` whose item is in `nocase`
/// takes its values from an index in `nocase`, and one compared in `binary` does not: `L`
/// again, the runs.
#[test]
fn a_key_past_the_index_or_in_another_collation() {
    let chosen = as_it_was();
    let (_c, _magoi, mut tx) = tables("sql_widened_keys", false);
    for text in [
        "CREATE TABLE us (id INTEGER PRIMARY KEY, s TEXT COLLATE nocase)".to_string(),
        "INSERT INTO us SELECT id, 'a' FROM u".to_string(),
        "CREATE TABLE ot (id INTEGER PRIMARY KEY, uid INTEGER, t TEXT COLLATE nocase)".to_string(),
        "CREATE INDEX ot_uid ON ot (uid)".to_string(),
        "CREATE INDEX ot_t ON ot (t)".to_string(),
        format!(
            "INSERT INTO ot VALUES {}",
            (1..=3_000)
                .map(|i| format!("({i}, {}, '{}')", i % 100 + 1, ["a", "A"][i % 2]))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        "ANALYZE".to_string(),
    ] {
        run(&mut tx, &text).unwrap();
    }
    let two = |t: &str| {
        format!(
            "SELECT u.id, (SELECT count(*) FROM {t} WHERE {t}.uid = u.id AND {t}.v = u.g) FROM u"
        )
    };
    assert!(!made_set(&tx, &two("ob"), &chosen));
    assert!(made_set(&tx, &two("oa"), &chosen));
    same_rows(&mut tx, &two("oa"), &chosen);
    let text = |by: &str| {
        format!("SELECT us.id FROM us WHERE us.s{by} IN (SELECT ot.t FROM ot WHERE ot.uid = us.id)")
    };
    assert!(made_set(&tx, &text(""), &chosen));
    same_rows(&mut tx, &text(""), &chosen);
    assert!(!made_set(&tx, &text(" COLLATE binary"), &chosen));
    same_rows(&mut tx, &text(" COLLATE binary"), &chosen);
}

/// The rows a run is made for (the review's): a select item under a `SELECT DISTINCT` with a
/// `GROUP BY` is made for each group, as without the `DISTINCT` (`u.g`'s 2 groups: `30 +
/// 1,000` against 111, the runs; a `DISTINCT` of its item alone, which no key proves away),
/// and under a `DISTINCT` alone for each row (100: the set);
/// a conjunct's runs no more than the rows the read gives, where the read answers a conjunct
/// by statistics: `ox`'s `uid = 1`, 7.5 rows as analysed, where its share of a tenth would
/// take 75 rows to reach the `IN` (`60 + 80` against 317, the set) and not 7.5 (`60 +
/// 800`, the runs).
#[test]
fn the_rows_a_run_is_made_for() {
    let chosen = as_it_was();
    let (_c, _magoi, mut tx) = tables("sql_widened_runs", true);
    for text in [
        "CREATE TABLE ox (id INTEGER PRIMARY KEY, uid INTEGER, v INTEGER NOT NULL)",
        "CREATE INDEX ox_uid ON ox (uid)",
        "INSERT INTO ox SELECT id, mod(id, 400) + 1, v FROM ob",
        "ANALYZE ox",
    ] {
        run(&mut tx, text).unwrap();
    }
    let item = "(SELECT count(*) FROM o WHERE o.uid = u.g)";
    let grouped = format!("SELECT DISTINCT {item} FROM u GROUP BY u.g");
    assert!(!made_set(&tx, &grouped, &chosen));
    same_rows(&mut tx, &grouped, &chosen);
    assert!(!made_set(&tx, &grouped.replace("DISTINCT ", ""), &chosen));
    let distinct = "SELECT DISTINCT u.g, (SELECT count(*) FROM o WHERE o.uid = u.id) FROM u";
    assert!(made_set(&tx, distinct, &chosen));
    same_rows(&mut tx, distinct, &chosen);
    let reached = "SELECT x.id FROM ox x WHERE x.v IN (SELECT oa.v FROM oa WHERE oa.uid = x.id) \
                   AND x.uid = 1";
    assert!(!made_set(&tx, reached, &chosen));
    same_rows(&mut tx, reached, &chosen);
    let all = "SELECT x.id FROM ox x WHERE x.v IN (SELECT oa.v FROM oa WHERE oa.uid = x.id)";
    assert!(made_set(&tx, all, &chosen));
}

/// The rows a conjunct's run is made for in the order evaluated (`docs/sql-filter-order-plan.md`,
/// the review's): `ow`, 3,000 rows like `ob`'s, its `c` no index answers, so `c = 7` keeps a
/// tenth of a value's guess, `1 / 300`, and no read caps the runs. Written before `c = 7`,
/// the `IN` is evaluated after it, for some 10 rows, `60 + 600` against 317: the runs, as
/// written the other way round; in the order written (`FilterOrder::Written`) for 3,000,
/// `60 + 2`: the set, as before the filter's order.
#[test]
fn the_runs_in_the_order_evaluated() {
    use crate::sql::plan::FilterOrder;
    let chosen = as_it_was();
    let (_c, _magoi, mut tx) = tables("sql_widened_order", false);
    for text in [
        "CREATE TABLE ow (id INTEGER PRIMARY KEY, v INTEGER NOT NULL, c INTEGER)".to_string(),
        "INSERT INTO ow SELECT id, v, id / 10 FROM ob".to_string(),
        "ANALYZE".to_string(),
    ] {
        run(&mut tx, &text).unwrap();
    }
    let set = "x.v IN (SELECT oa.v FROM oa WHERE oa.uid = x.id)";
    let before = format!("SELECT x.id FROM ow x WHERE {set} AND x.c = 7");
    let after = format!("SELECT x.id FROM ow x WHERE x.c = 7 AND {set}");
    let written = Choices {
        filter_order: Some(FilterOrder::Written),
        ..as_it_was()
    };
    for text in [&before, &after] {
        assert!(!made_set(&tx, text, &chosen), "{text}");
        same_rows(&mut tx, text, &chosen);
    }
    assert!(made_set(&tx, &before, &written));
    same_rows(&mut tx, &before, &written);
    assert!(!made_set(&tx, &after, &written));
    let all = "SELECT x.id FROM ow x WHERE x.v IN (SELECT oa.v FROM oa WHERE oa.uid = x.id)";
    assert!(made_set(&tx, all, &chosen));
}

/// (b) with two equalities on one outer column (the review's): `u.g` is one column, its
/// values `u_g`'s, not `(g, id)`'s: 10 values and 10,000 over both, the runs; 5,000, the
/// set.
#[test]
fn exists_of_one_outer_column_twice() {
    let (_c, _magoi, mut tx) = tables("sql_widened_twice", false);
    for text in [
        "CREATE TABLE nn (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER)",
        "INSERT INTO nn SELECT id, g, g FROM n",
        "CREATE INDEX u_gi ON u (g, id)",
    ] {
        run(&mut tx, text).unwrap();
    }
    let with = |g: u64| {
        let given: &[(&str, &[u64])] =
            &[("u_pkey", &[10_000]), ("u_g", &[g]), ("u_gi", &[g, 10_000])];
        Choices {
            lengths: Some(vec![10_000]),
            weigh: Some(Weigh::Rule),
            tuning: Some(Tuning::ALL),
            statistics: Some(Analysed::Given(vec![Some(Statistics::given(
                10_000, given,
            ))])),
            ..as_it_was()
        }
    };
    let text = "SELECT u.id FROM u WHERE EXISTS (SELECT 1 FROM nn WHERE nn.a = u.g AND nn.b = u.g)";
    assert!(!made_set(&tx, text, &with(10)));
    assert!(made_set(&tx, text, &with(5_000)));
    same_rows(&mut tx, text, &with(5_000));
}

/// What a plan reads: a block not estimated reads its numbers for the rule widened by
/// statistics only where a candidate needs them, an index answering its correlation or its
/// outer columns no key: the block's sources' and the subquery's table's for (a), the
/// block's for (b); none more for an `EXISTS` an index answers, which the rule turns away
/// as before; none more with the section off.
#[test]
fn what_a_plan_reads() {
    let (_c, _magoi, tx) = tables("sql_widened_reads", true);
    let reads = |text: &str, choices: &Choices| {
        note::lengths();
        note::statistics();
        plan_with(&tx, text, choices);
        (note::lengths(), note::statistics())
    };
    let chosen = as_it_was();
    let aggregate = "SELECT u.id, (SELECT count(*) FROM o WHERE o.uid = u.id) FROM u";
    let (on, before) = (reads(aggregate, &chosen), reads(aggregate, &off()));
    assert!(
        on.0 >= before.0 + 2 && on.1 >= before.1 + 2,
        "{on:?} {before:?}"
    );
    let exists = "SELECT u.id FROM u WHERE EXISTS (SELECT 1 FROM n WHERE n.g = u.g)";
    let (on, before) = (reads(exists, &chosen), reads(exists, &off()));
    assert!(on.0 > before.0 && on.1 > before.1, "{on:?} {before:?}");
    let indexed = "SELECT u.id FROM u WHERE EXISTS (SELECT 1 FROM o WHERE o.uid = u.id)";
    assert_eq!(reads(indexed, &chosen), reads(indexed, &off()));
}

/// Gate 1 of `docs/sql-new-reads-plan.md` (stage 6's rule widened, the set keyed): an `EXISTS`
/// and a `NOT EXISTS` an index answers the correlation of, their outer column a key (`q.id`,
/// 1,000 rows), weighed with the set priced keyed: `o`'s 100 values of `uid` a set of 100
/// rows, a probe `0.1 * log2 100` and its one match tried, 0.3, the read twice over 1,000
/// runs, 2, and the key made once, some 3 against a run's 11 and the first row it finds, 10:
/// the set; as it was, the runs. Of `u`'s 100 rows, 20 for the read twice: the runs. Their
/// outer column no key and of 2 values (`u.g` against `oa_v`): the runs (check (3),
/// `MANY_VALUES`); under a `LIMIT` with no sort key: the runs.
#[test]
fn exists_an_index_answers_weighed_keyed() {
    let (_c, _magoi, mut tx) = tables("sql_widened_keyed", true);
    let keyed = Choices::default();
    for form in ["EXISTS", "NOT EXISTS"] {
        let fewer = format!("SELECT u.id FROM u WHERE {form} (SELECT 1 FROM o WHERE o.uid = u.id)");
        assert!(!made_set(&tx, &fewer, &keyed), "{form}");
        let text = format!("SELECT q.id FROM q WHERE {form} (SELECT 1 FROM o WHERE o.uid = q.id)");
        assert!(made_set(&tx, &text, &keyed), "{form}");
        assert!(!made_set(&tx, &text, &as_it_was()), "{form}");
        same_rows(&mut tx, &text, &keyed);
        let few = format!("SELECT u.id FROM u WHERE {form} (SELECT 1 FROM oa WHERE oa.v = u.g)");
        assert!(!made_set(&tx, &few, &keyed), "{form}");
        let limited = format!("{text} LIMIT 3");
        assert!(!made_set(&tx, &limited, &keyed), "{form}");
    }
}
