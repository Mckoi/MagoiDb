//! A subquery in `FROM` merged into a block run for each row (`docs/sql-heuristics-plan.md`,
//! section 9), by hand, on `sub_joins`' tables: the plain case (a key's `EXISTS`) made a set
//! over the merged block, as it was a set before; the three shapes stage 6's rule turns
//! away (one outer row, a `LIMIT` with no sort key, outer columns no key) merged into each
//! run, through the index; not merged: a subquery with a conjunct that can fail, one past
//! `MERGE_NODES`, an equality in a collation its index is not in, and a made read whose
//! pick takes an index of constants; two merged into one run, their marks kept; the
//! section off; each statement's rows against the reference at three factors.

use super::sub_joins::setup;
use super::support::{Sim, check_text, plan_with, rows_with, run, setup_tables};
use crate::model::tables::{Tx, Value};
use crate::sql::exec::note::{self, RULES, Rule};
use crate::sql::exec::{HOLD_BYTES, WALK_FACTOR};
use crate::sql::plan::{Choices, Reads, Tuning};

/// `sub_joins`' tables, and `p` (a TEXT `name` in `binary`, an INTEGER `k`; an index on
/// `k` and then one on `name`), `p2` (the same, its index on `name` first) and `q` (a
/// TEXT `name` in `nocase`).
fn tables(name: &str) -> (impl Sized, impl Sized, Tx<Sim>) {
    let (c, engine, db) = setup_tables(name);
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    for text in [
        "CREATE TABLE p (id INTEGER PRIMARY KEY, name TEXT, k INTEGER)",
        "CREATE INDEX p_k ON p (k)",
        "CREATE INDEX p_name ON p (name)",
        "CREATE TABLE p2 (id INTEGER PRIMARY KEY, name TEXT, k INTEGER)",
        "CREATE INDEX p2_name ON p2 (name)",
        "CREATE INDEX p2_k ON p2 (k)",
        "CREATE TABLE q (id INTEGER PRIMARY KEY, name TEXT COLLATE nocase)",
        "INSERT INTO p VALUES (1, 'ann', 1), (2, 'bob', 1), (3, 'Ann', 2)",
        "INSERT INTO p2 SELECT * FROM p",
        "INSERT INTO q VALUES (1, 'ANN'), (2, 'bob'), (3, 'cy')",
    ] {
        run(&mut tx, text).unwrap_or_else(|e| panic!("{text}: {e:?}"));
    }
    (c, engine, tx)
}

/// Section 9 off, every other section on.
fn off() -> Choices {
    Choices {
        tuning: Some(Tuning {
            runs: false,
            ..Tuning::ALL
        }),
        ..Choices::default()
    }
}

/// `text`'s plan under `choices`, its text, and the rules that fired.
fn planned(tx: &Tx<Sim>, text: &str, choices: &Choices) -> (String, [u64; RULES]) {
    note::rules();
    let plan = plan_with(tx, text, choices);
    let fired = note::rules();
    (check_text(&plan), fired)
}

/// Whether a set was made of a subquery among `fired`.
fn made(fired: &[u64; RULES]) -> bool {
    [Rule::SubSet, Rule::SubAnti, Rule::SubGrouped]
        .iter()
        .any(|r| fired[*r as usize] > 0)
}

/// `rows` sorted.
fn sorted(mut rows: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    rows.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
    rows
}

/// `text` gives the reference's rows, as a set, with the section on and off, at three
/// factors; and whether it was merged into a run, and a set made, with it on.
fn merged(tx: &mut Tx<Sim>, text: &str) -> (bool, bool, String) {
    let reference = Choices {
        reads: Reads::Held,
        ..Choices::default()
    };
    let want = sorted(rows_with(tx, text, &reference, WALK_FACTOR, HOLD_BYTES).unwrap());
    for choices in [Choices::default(), off()] {
        for factor in [0, WALK_FACTOR, u64::MAX] {
            let got = rows_with(tx, text, &choices, factor, HOLD_BYTES).unwrap();
            assert_eq!(sorted(got), want, "{text} at {factor}");
        }
    }
    let (text_of, fired) = planned(tx, text, &Choices::default());
    let (_, without) = planned(tx, text, &off());
    assert_eq!(without[Rule::FromMergedRun as usize], 0, "{text}");
    (
        fired[Rule::FromMergedRun as usize] > 0,
        made(&fired),
        text_of,
    )
}

/// The plain case, a key's `EXISTS`: merged into its run, and still made a set, which now
/// reads `orders` itself where it read the subquery made first; as before with the
/// section off, the set over the subquery.
#[test]
fn the_plain_case_still_a_set() {
    let (_c, _magoi, mut tx) = tables("sql_runs_plain");
    let text = "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM \
                (SELECT * FROM orders WHERE total > 2) o WHERE o.user_id = u.id)";
    let (runs, set, plan) = merged(&mut tx, text);
    assert!(runs && set, "{plan}");
    assert!(plan.contains("scan orders AS o"), "{plan}");
    let (before, fired) = planned(&tx, text, &off());
    assert!(
        made(&fired) && !before.contains("scan orders AS o"),
        "{before}"
    );
}

/// The three shapes stage 6's rule turns away, each merged into its runs and read through
/// `orders_user` made from the captured value: one outer row, a `LIMIT` with no sort key,
/// and outer columns no key.
#[test]
fn the_shapes_the_rule_turns_away() {
    let (_c, _magoi, mut tx) = tables("sql_runs_shapes");
    let inner = "(SELECT * FROM orders WHERE total > 2) o";
    for text in [
        format!(
            "SELECT u.id FROM users u WHERE u.id = 1 AND EXISTS (SELECT 1 FROM {inner} WHERE o.user_id = u.id)"
        ),
        format!(
            "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM {inner} WHERE o.user_id = u.id) LIMIT 2"
        ),
        format!(
            "SELECT n.id FROM notes n WHERE EXISTS (SELECT 1 FROM {inner} WHERE o.user_id = n.user_id)"
        ),
        format!(
            "SELECT n.id FROM notes n WHERE NOT EXISTS (SELECT 1 FROM {inner} WHERE o.user_id = n.user_id)"
        ),
    ] {
        let (runs, set, plan) = merged(&mut tx, &text);
        assert!(runs && !set, "{text}\n{plan}");
        assert!(
            plan.contains("index orders_user, made when the read opens"),
            "{text}\n{plan}"
        );
    }
}

/// Not merged into a run: a subquery with a conjunct that can fail; one whose conjuncts pass
/// `MERGE_NODES`; two that stage 6's copy would refuse merged and takes as they are, each
/// made a set (the review's): a conjunct of the block naming an item that can fail, and an
/// aggregate's argument within `MERGE_NODES` that the items it names put past it; one no
/// index of which answers its equality (`notes.user_id`); an equality
/// in `nocase` beside `p_name` in `binary`; and `p`'s `k = 1`,
/// whose index `p_k` comes first in the schema, taken by the made read's pick over `p_name`;
/// beside them the shapes that are merged: the equality in `binary`, and `p2`, whose index
/// on `name` comes first.
#[test]
fn what_is_not_merged_into_a_run() {
    let (_c, _magoi, mut tx) = tables("sql_runs_not");
    let exists = |inner: &str, eq: &str| {
        format!("SELECT q.id FROM q WHERE EXISTS (SELECT 1 FROM {inner} x WHERE {eq})")
    };
    let fails = exists(
        "(SELECT * FROM orders WHERE 10 / (total - 5) > 0)",
        "x.user_id = q.id",
    );
    let list: Vec<String> = (0..1_100).map(|i| i.to_string()).collect();
    let tall = exists(
        &format!("(SELECT * FROM orders WHERE at IN ({}))", list.join(", ")),
        "x.user_id = q.id",
    );
    let named_fails = exists(
        "(SELECT user_id, at + 1 AS a FROM orders)",
        "x.user_id = q.id AND x.a > 1",
    );
    // 300 namings of an item of 3 nodes beside 100 conditions on a bare column, one `AND`:
    // 601 nodes, 1,201 with the items in, 900 copied.
    fn balanced(leaves: &[&str]) -> String {
        match leaves {
            [leaf] => leaf.to_string(),
            _ => {
                let (left, right) = leaves.split_at(leaves.len() / 2);
                format!("({} AND {})", balanced(left), balanced(right))
            }
        }
    }
    let mut leaves = vec!["x.a"; 300];
    leaves.extend(["x.user_id > 0"; 100]);
    let tall_argument = format!(
        "SELECT q.id, (SELECT count({}) FROM (SELECT user_id, at > total AS a FROM orders) x \
         WHERE x.user_id = q.id) FROM q",
        balanced(&leaves)
    );
    for text in [&named_fails, &tall_argument] {
        let (runs, set, plan) = merged(&mut tx, text);
        assert!(!runs && set, "{text}\n{plan}");
    }
    let unindexed = exists("(SELECT * FROM notes)", "x.user_id = q.id");
    let nocase = exists("(SELECT * FROM p)", "x.name = q.name COLLATE nocase");
    let binary = exists("(SELECT * FROM p)", "x.name = q.name COLLATE binary");
    let constants = exists(
        "(SELECT * FROM p WHERE k = 1)",
        "x.name = q.name COLLATE binary",
    );
    let named_first = exists(
        "(SELECT * FROM p2 WHERE k = 1)",
        "x.name = q.name COLLATE binary",
    );
    for (text, want) in [
        (&fails, false),
        (&tall, false),
        (&unindexed, false),
        (&nocase, false),
        (&binary, true),
        (&constants, false),
        (&named_first, true),
    ] {
        let (runs, _, plan) = merged(&mut tx, text);
        assert_eq!(runs, want, "{text}\n{plan}");
    }
}

/// A source dropped after a merge into a run (the review's): `x`'s `LEFT JOIN` of `users`
/// on its key, merged into the `EXISTS`'s block with `orders` beside `notes`, is dropped in
/// the pass's next round, and its mark goes with it, so that `notes`, read through its key
/// for the captured value, is no merged table: stage 6's rule (1) sees its read and keeps the
/// runs (`n.user_id = x.user_id` joins the two without the correlation, rule 12).
#[test]
fn a_source_dropped_after_a_merge_into_a_run() {
    let (_c, _magoi, mut tx) = tables("sql_runs_dropped");
    let text = "SELECT q.id FROM q WHERE EXISTS (SELECT 1 FROM \
                (SELECT o.* FROM orders o LEFT JOIN users u2 ON u2.id = o.user_id) x, notes n \
                WHERE x.user_id = q.id AND n.id = q.id AND n.user_id = x.user_id)";
    let (runs, set, plan) = merged(&mut tx, text);
    assert!(runs && !set, "{plan}");
    let (_, fired) = planned(&tx, text, &Choices::default());
    assert!(fired[Rule::Dropped as usize] > 0, "{plan}");
    assert!(plan.contains("index notes_pkey"), "{plan}");
}

/// Two subqueries in `FROM` merged into one run in two rounds, each through its own index
/// for the captured value: stage 6's rule (1) passes over both tables' reads, so the key's
/// `EXISTS` is still made a set; with section 9 off, a set over the two subqueries.
#[test]
fn two_merged_into_one_run() {
    let (_c, _magoi, mut tx) = tables("sql_runs_two");
    let text = "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM \
                (SELECT * FROM orders WHERE total > 2) o, (SELECT * FROM notes) n \
                WHERE o.user_id = u.id AND n.id = u.id AND n.user_id = o.user_id)";
    let (runs, set, plan) = merged(&mut tx, text);
    assert!(runs && set, "{plan}");
    let (_, fired) = planned(&tx, text, &Choices::default());
    assert_eq!(fired[Rule::FromMergedRun as usize], 2, "{plan}");
}
