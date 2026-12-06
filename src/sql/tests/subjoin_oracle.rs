//! The oracle of the subqueries made joins (`docs/sql-subquery-joins-plan.md`, section 18,
//! `subjoin_oracle`; `SUBJOIN_ORACLE_SEED`, `SUBJOIN_ORACLE_N`): on `proof_oracle`'s
//! tables, a block of one to three sources and one or two correlated subqueries of a form
//! drawn (`EXISTS`, `NOT EXISTS`, `IN`, `NOT IN`, a scalar aggregate), correlated by one
//! or two equalities, or by an equality and a comparison, a level nested inside by a coin,
//! beside a conjunct that can fail which the subquery guards; and probes that must not
//! fire: a subquery with a conjunct that can fail, a window, a `NOT IN` of a column that
//! can be NULL, two tables joined only through the captured value, an aggregate correlated
//! by `<`, an INTEGER `sum`, a block of one table with sort keys and a window. Each run as
//! the reference (every table scanned and held, the loops as written), under
//! `Rewrites::Merges` as written, and under `Weigh::Always` at a factor of 0, of `WALK_FACTOR` and of
//! `u64::MAX`, with the loops as written and as chosen, and as written with every set held
//! keyed (`docs/sql-new-reads-plan.md`, section 18), weighed by the estimate
//! (`Weigh::Chosen`) as chosen, and under the default (the rule) as chosen; and half the
//! statements, drawn by a generator of their own (`support::TUNED_SEED`), since every one
//! would make the test half again as long, under the default at the other two factors and
//! at the factor of the table's length, and with no section of
//! `docs/sql-heuristics-plan.md` on (`Tuning::NONE`) at the three factors (its section 13).
//!
//! - **The rows are one set**, each row as often; with a window, whose sort keys are
//!   every result column, one sequence.
//! - **Errors**: as written, `Always` fails only where the reference fails (section 11);
//!   as chosen, the rows are held wherever both run.
//! - **What fired**: each rule built is counted on the statements it fired on, above zero;
//!   the statements the default made a join on, above zero; each probe fired none of the
//!   rules it must not.
//! - **What is known**: `check_known` on every statement's reference rows; `check_text`
//!   on every plan.
//! - **Statistics** (`docs/sql-heuristics-plan.md`, section 13): a third of the statements,
//!   drawn by a generator of their own, planned under the default in a transaction where
//!   `ANALYZE` ran, so that the rule widened by statistics weighs them (section 8), their
//!   rows the reference's wherever both run; the statements the rule made a join of there
//!   and not without statistics, above zero.
//! - **A subquery in `FROM` merged into a run** (`docs/sql-heuristics-plan.md`, section 9):
//!   a third of the statements, drawn by a generator of their own, written again with each
//!   inner table a subquery in `FROM` (`(SELECT * FROM k2) s`), under the default and with
//!   the section off, their rows the reference's of the same text wherever both run; the
//!   statements merged into a run, above zero.
//!
//! **Section 13's blocks** (`docs/sql-ordered-reads-plan.md`, sections 13 and 17), a test of
//! their own, drawn by a generator of its own: a block of `k1` alone with sort keys that order
//! every row (`a.id` last) and a window, one or two correlated subqueries of the forms above,
//! in its `WHERE` or its items; as chosen (rule 14 lifted) at three factors, the table's and
//! under the one-row budget, with the rule as it was (`InOrder::sorted_blocks` off), with
//! its heuristic off and with a select item's subquery as gate 2 left it
//! (`InOrder::items_sorted` off, `docs/sql-rule14-items-plan.md`), each the reference's
//! sequence wherever both run; the statements a subquery of was made a join, and those a
//! select item's was, above zero, and none of the latter with `items_sorted` off. These tables
//! are short, so a read in the keys' order is past the executor's budget and the block sorts
//! whatever is done (the rule's lifting outright); `tests/in_order.rs`'s `rule_14_lifted`
//! holds the other case.

use super::proof_oracle;
use super::support::{
    ANALYSED_SEED, Facts, Sim, TUNED_SEED, check_known, check_text, made_joins, run, setup_tables,
};
use crate::model::tables::{Tx, Value};
use crate::sql::exec::note::{self, RULES, Rule};
use crate::sql::exec::{self, Factor, WALK_FACTOR};
use crate::sql::plan::{Choices, InOrder, LoopOrder, NewReads, Reads, Rewrites, Tuning, Weigh};
use crate::sql::{self, Error, Params};
use crate::test_support::Rng;

/// The rules a subquery made a join notes, each asserted to fire on a statement.
const BUILT: &[Rule] = &[Rule::SubSet, Rule::SubAnti, Rule::SubGrouped];

/// A statement drawn: its text, whether its rows come in a sequence that decides, and the
/// rules it must not fire.
struct Drawn {
    text: String,
    sequence: bool,
    must_not: &'static [Rule],
}

/// Picks one of `list`.
fn pick<'a>(rng: &mut Rng, list: &[&'a str]) -> &'a str {
    list[rng.below(list.len() as u64) as usize]
}

/// The outer block's `FROM` and the outer columns a subquery may correlate on, each with
/// whether it is never NULL in the block's rows.
fn outer_from(rng: &mut Rng) -> (String, Vec<(&'static str, bool)>) {
    let mut from = String::from("k1 a");
    let mut columns = vec![
        ("a.id", true),
        ("a.x", false),
        ("a.u", false),
        ("a.a", true),
        ("a.b", true),
    ];
    match rng.below(4) {
        0 => {
            from.push_str(" JOIN k2 b ON b.k1_id = a.id");
            columns.push(("b.y", false));
        }
        1 => {
            from.push_str(" LEFT JOIN k2 b ON b.k1_id = a.id");
            columns.push(("b.y", false));
        }
        _ => {}
    }
    if rng.one_in(4) {
        from.push_str(match rng.below(2) {
            0 => " JOIN k3 c ON c.k1_id = a.id",
            _ => " LEFT JOIN k3 c ON c.k1_id = a.id",
        });
        columns.push(("c.z", false));
    }
    (from, columns)
}

/// An inner table, its alias `s`, and the columns of it an equality may take, each paired
/// with the outer columns of a type it compares with.
/// An inner table and its keys, each with the outer columns it may equal.
type Inner = (
    &'static str,
    &'static [(&'static str, &'static [&'static str])],
);

const INNER: &[Inner] = &[
    (
        "k3 s",
        &[
            ("s.k1_id", &["a.id", "a.a", "a.b", "a.x", "b.y"]),
            ("s.z", &["a.x", "a.u", "a.b", "b.y", "c.z"]),
        ],
    ),
    (
        "k2 s",
        &[
            ("s.k1_id", &["a.id", "a.a", "a.x", "c.z"]),
            ("s.y", &["a.x", "a.b", "a.u"]),
        ],
    ),
    (
        "k1 s",
        &[
            ("s.x", &["a.x", "a.b", "b.y"]),
            ("s.a", &["a.b", "a.a", "a.id"]),
            ("s.u", &["a.u", "a.id"]),
        ],
    ),
];

/// A condition of an inner table's own, or none.
fn own(rng: &mut Rng, table: &str) -> &'static str {
    match (table, rng.below(4)) {
        ("k3 s", 0) => " AND s.z > 1",
        ("k3 s", 1) => " AND s.w <> 'a'",
        ("k2 s", 0) => " AND s.y IS NOT NULL",
        ("k2 s", 1) => " AND s.s = 'q'",
        ("k1 s", 0) => " AND s.b = 1",
        ("k1 s", 1) => " AND s.t IS NOT NULL",
        _ => "",
    }
}

/// A correlated subquery's `FROM` and `WHERE`, correlated by one or two equalities on the
/// outer columns there are, or by an equality and a comparison; and an inner column of it
/// for an `IN`'s item.
fn correlated(rng: &mut Rng, outer: &[(&str, bool)]) -> (String, &'static str) {
    let (table, keys) = INNER[rng.below(INNER.len() as u64) as usize];
    let has = |c: &str| outer.iter().any(|(o, _)| *o == c);
    let mut equalities = Vec::new();
    for (inner, outers) in keys {
        let usable: Vec<&str> = outers.iter().copied().filter(|o| has(o)).collect();
        if !usable.is_empty() {
            equalities.push(format!("{inner} = {}", pick(rng, &usable)));
        }
    }
    let first = rng.below(equalities.len() as u64) as usize;
    let mut text = format!("FROM {table} WHERE {}", equalities[first]);
    if equalities.len() > 1 && rng.one_in(3) {
        text.push_str(&format!(
            " AND {}",
            equalities[(first + 1) % equalities.len()]
        ));
    }
    text.push_str(own(rng, table));
    if rng.one_in(6) {
        // A comparison in the correlation: no set takes it.
        text.push_str(match table {
            "k3 s" => " AND s.z >= a.b",
            "k2 s" => " AND s.y >= a.b",
            _ => " AND s.id >= a.b",
        });
    }
    if rng.one_in(6) {
        // A level nested inside: a set of its own, or one whose outer value is two
        // levels up.
        let column = match table {
            "k1 s" => "s.id",
            _ => "s.k1_id",
        };
        text.push_str(&match rng.below(2) {
            0 => format!(" AND EXISTS (SELECT 1 FROM k2 t WHERE t.k1_id = {column})"),
            _ => " AND EXISTS (SELECT 1 FROM k2 t WHERE t.k1_id = a.id)".to_string(),
        });
    }
    let item = match table {
        "k3 s" => pick(rng, &["s.k1_id", "s.z"]),
        "k2 s" => pick(rng, &["s.k1_id", "s.y"]),
        _ => pick(rng, &["s.id", "s.x", "s.a"]),
    };
    (text, item)
}

/// A conjunct form: its text, over the outer columns there are.
fn conjunct_form(rng: &mut Rng, outer: &[(&str, bool)]) -> String {
    let (body, item) = correlated(rng, outer);
    match rng.below(4) {
        0 => format!("EXISTS (SELECT 1 {body})"),
        1 => format!("NOT EXISTS (SELECT 1 {body})"),
        2 => {
            let operand = pick(rng, &["a.id", "a.x", "a.a"]);
            format!("{operand} IN (SELECT {item} {body})")
        }
        _ => {
            // Both sides never NULL: an item a key, or a column its own equality holds.
            let operand = pick(rng, &["a.id", "a.a", "a.b"]);
            let item = match item {
                "s.k1_id" if body.starts_with("FROM k2") => "s.k1_id",
                _ if body.starts_with("FROM k1") => "s.a",
                _ => "s.k1_id",
            };
            let body = match body.starts_with("FROM k3") {
                true => format!("{body} AND s.k1_id IS NOT NULL"),
                false => body,
            };
            format!("{operand} NOT IN (SELECT {item} {body})")
        }
    }
}

/// A scalar aggregate: its text.
fn scalar_form(rng: &mut Rng, outer: &[(&str, bool)]) -> String {
    let (body, item) = correlated(rng, outer);
    let aggregate = match rng.below(6) {
        0 => "count(*)".to_string(),
        1 => format!("max({item})"),
        2 => format!("min({item})"),
        3 => format!("avg({item})"),
        4 => format!("count(DISTINCT {item})"),
        _ => "count(*) + 1".to_string(),
    };
    format!("(SELECT {aggregate} {body})")
}

/// A statement drawn: a block of one to three sources and one or two subqueries, or a probe.
fn draw(rng: &mut Rng) -> Drawn {
    if rng.one_in(5) {
        return probe(rng);
    }
    let (from, outer) = outer_from(rng);
    let mut items = vec!["a.id".to_string()];
    let mut conjuncts = Vec::new();
    let subqueries = 1 + rng.below(2);
    for _ in 0..subqueries {
        match rng.below(3) {
            0 => items.push(scalar_form(rng, &outer)),
            _ => conjuncts.push(conjunct_form(rng, &outer)),
        }
    }
    // A conjunct that can fail, which the subquery before it guards (section 11).
    if rng.one_in(6) && outer.iter().any(|(c, _)| *c == "a.x") {
        let (guard, fails) = match rng.below(2) {
            0 => (
                "EXISTS (SELECT 1 FROM k2 s WHERE s.k1_id = a.id)",
                "10 / (a.x - 3) > 0",
            ),
            _ => (
                "NOT EXISTS (SELECT 1 FROM k2 s WHERE s.k1_id = a.id)",
                "10 / (a.x - 1) > 0",
            ),
        };
        conjuncts.push(guard.to_string());
        conjuncts.push(fails.to_string());
    }
    // One at a later table, written before the subquery that guards it: it waits, and is
    // evaluated after the `ON`'s equalities (`c.z` is 3 for `k1_id` 3, which `k2` lacks).
    if rng.one_in(6) && outer.iter().any(|(c, _)| *c == "c.z") {
        conjuncts.push("10 / (c.z - 3) > 0".to_string());
        conjuncts.push("EXISTS (SELECT 1 FROM k2 s WHERE s.k1_id = a.id)".to_string());
    }
    if outer.iter().any(|(c, _)| *c == "b.y") && rng.one_in(4) {
        items.push("b.y".to_string());
    }
    let grouped = rng.one_in(6);
    let distinct = !grouped && rng.one_in(6);
    if grouped {
        // Grouped by `a.b`: its items a key and aggregates.
        items = vec!["a.b".to_string(), "count(*)".to_string()];
        if rng.one_in(2) {
            items.push("(SELECT count(*) FROM k3 s WHERE s.k1_id = a.b)".to_string());
        }
    }
    let named: Vec<String> = (items.iter().enumerate())
        .map(|(k, item)| format!("{item} AS r{k}"))
        .collect();
    let mut text = format!(
        "SELECT {}{} FROM {from}",
        if distinct { "DISTINCT " } else { "" },
        named.join(", ")
    );
    if !conjuncts.is_empty() {
        text.push_str(&format!(" WHERE {}", conjuncts.join(" AND ")));
    }
    if grouped {
        text.push_str(" GROUP BY a.b");
    }
    let mut sequence = false;
    if rng.one_in(5) {
        let keys: Vec<String> = (0..items.len()).map(|k| format!("r{k}")).collect();
        text.push_str(&format!(" ORDER BY {}", keys.join(", ")));
        if rng.one_in(2) {
            text.push_str(&format!(" LIMIT {}", 1 + rng.below(4)));
            sequence = true;
        }
    }
    Drawn {
        text,
        sequence,
        must_not: &[],
    }
}

/// A probe: a statement whose subquery no rule may make a join.
fn probe(rng: &mut Rng) -> Drawn {
    let (text, must_not): (&str, &'static [Rule]) = match rng.below(8) {
        0 => (
            "SELECT a.id FROM k1 a WHERE EXISTS (SELECT 1 FROM k3 s WHERE s.k1_id = a.id \
             AND s.z / 1 >= 0)",
            BUILT,
        ),
        1 => (
            "SELECT a.id FROM k1 a WHERE EXISTS (SELECT 1 FROM k3 s WHERE s.k1_id = a.id \
             LIMIT 1)",
            BUILT,
        ),
        2 => (
            "SELECT a.id FROM k1 a WHERE a.x NOT IN (SELECT s.z FROM k3 s \
             WHERE s.k1_id = a.id)",
            BUILT,
        ),
        3 => (
            "SELECT a.id FROM k1 a WHERE EXISTS (SELECT 1 FROM k3 s, k2 t \
             WHERE s.k1_id = a.id AND t.k1_id = a.id)",
            BUILT,
        ),
        4 => (
            "SELECT a.id, (SELECT count(*) FROM k3 s WHERE s.k1_id < a.id) FROM k1 a",
            BUILT,
        ),
        5 => (
            "SELECT a.id, (SELECT sum(s.z) FROM k3 s WHERE s.k1_id = a.id) FROM k1 a",
            BUILT,
        ),
        6 => (
            "SELECT a.id FROM k1 a WHERE EXISTS (SELECT 1 FROM k3 s WHERE s.k1_id = a.id) \
             ORDER BY a.id LIMIT 3",
            BUILT,
        ),
        _ => (
            "SELECT a.id FROM k1 a WHERE EXISTS (SELECT 1 FROM k3 s WHERE s.k1_id = a.id \
             AND s.z >= a.b)",
            &[Rule::SubSet, Rule::SubAnti, Rule::SubGrouped],
        ),
    };
    Drawn {
        text: text.to_string(),
        sequence: text.contains("LIMIT 3"),
        must_not,
    }
}

/// What `text` gives planned by `choices` and run at `factor`: its rows or its
/// evaluation's error, and what each rule fired while it was planned.
fn rows(
    tx: &mut Tx<Sim>,
    text: &str,
    choices: &Choices,
    factor: impl Into<Factor>,
) -> (Result<Vec<Vec<Value>>, Error>, [u64; RULES]) {
    let prepared = sql::prepare(text).unwrap_or_else(|e| panic!("{text}: {e:?}"));
    note::rules();
    let plan = sql::create_plan_with(tx, &prepared, &Params::new(), choices)
        .unwrap_or_else(|e| panic!("{text}: {e:?}"));
    let fired = note::rules();
    check_text(&plan);
    let result = exec::run_with(tx, plan, factor).map(|r| r.rows().to_vec());
    if let Err(err) = &result
        && !matches!(err, Error::Evaluation { .. })
    {
        panic!("{text}: {err:?}");
    }
    (result, fired)
}

/// `rows` sorted, so that two lists of the same rows are equal.
fn sorted(rows: &[Vec<Value>]) -> Vec<String> {
    let mut all: Vec<String> = rows.iter().map(|r| format!("{r:?}")).collect();
    all.sort();
    all
}

#[test]
fn subqueries_made_joins_give_the_references_rows() {
    let seed = std::env::var("SUBJOIN_ORACLE_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0x5355_424a);
    let n: usize = std::env::var("SUBJOIN_ORACLE_N")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(300);
    let (_c, _magoi, db) = setup_tables("sql_subjoin_oracle");
    let mut tx = db.begin().unwrap();
    proof_oracle::tables(&mut tx);
    // The same tables in a transaction of their own, analysed.
    let mut analysed = db.begin().unwrap();
    proof_oracle::tables(&mut analysed);
    run(&mut analysed, "ANALYZE").unwrap();
    let mut share = Rng::new(ANALYSED_SEED);
    let mut widened = 0u64;
    let mut wraps = Rng::new(ANALYSED_SEED ^ 0x7275_6e73);
    let mut merged_runs = 0u64;
    let mut rng = Rng::new(seed);
    let reference = Choices {
        order: LoopOrder::Written,
        reads: Reads::Held,
        ..Choices::default()
    };
    let merges = Choices {
        order: LoopOrder::Written,
        rewrites: Rewrites::Merges,
        ..Choices::default()
    };
    let always = |order: LoopOrder| Choices {
        order,
        weigh: Some(Weigh::Always),
        ..Choices::default()
    };
    let as_chosen = Choices::default();
    let untuned = Choices {
        tuning: Some(Tuning::NONE),
        ..Choices::default()
    };
    // The share planned with no section of `docs/sql-heuristics-plan.md` on and run as chosen
    // at the factor of the table's length (its section 13), and its runs held against the
    // reference.
    let mut tuned_share = Rng::new(TUNED_SEED);
    let (mut untuned_ran, mut measured_ran) = (0u64, 0u64);
    let mut fired_on = [0u64; RULES];
    let mut facts = Facts::default();
    let (mut probes, mut failed, mut chosen_failed, mut ruled) = (0, 0, 0, 0u64);
    for _ in 0..n {
        let drawn = draw(&mut rng);
        let text = &drawn.text;
        let (want, _) = rows(&mut tx, text, &reference, 0);
        if let Ok(want) = &want {
            check_known(&tx, text, want, false, &mut facts);
        } else {
            failed += 1;
        }
        let same = |got: &Result<Vec<Vec<Value>>, Error>, how: &str| match (&want, got) {
            (Ok(want), Ok(got)) if drawn.sequence => {
                assert_eq!(got, want, "{text}: {how}");
            }
            (Ok(want), Ok(got)) => assert_eq!(sorted(got), sorted(want), "{text}: {how}"),
            (Err(_), _) => {}
            (Ok(_), Err(err)) => panic!("{text}: {how} failed where the reference ran: {err:?}"),
        };
        let (got, _) = rows(&mut tx, text, &merges, 0);
        same(&got, "Merges");
        let mut any = [0u64; RULES];
        for factor in [0, WALK_FACTOR, u64::MAX] {
            let (got, fired) = rows(&mut tx, text, &always(LoopOrder::Written), factor);
            same(&got, &format!("Always as written at {factor}"));
            for (a, f) in any.iter_mut().zip(fired) {
                *a += f;
            }
            let (got, _) = rows(&mut tx, text, &always(LoopOrder::Chosen), factor);
            match (&want, &got) {
                (Ok(_), Err(_)) => chosen_failed += 1,
                _ if got.is_err() => {}
                _ => same(&got, &format!("Always as chosen at {factor}")),
            }
            // Every set held keyed (`docs/sql-new-reads-plan.md`, section 18), the loops as
            // written: as `Always` as written, which keys none, it fails only where the
            // reference fails.
            let keyed = Choices {
                new_reads: Some(NewReads {
                    margin: false,
                    ..NewReads::ALL
                }),
                ..always(LoopOrder::Written)
            };
            let (got, _) = rows(&mut tx, text, &keyed, factor);
            same(&got, &format!("Always as written, keyed, at {factor}"));
        }
        // Weighed by the estimate (section 10): the rows wherever both run.
        let weighed = Choices {
            weigh: Some(Weigh::Chosen),
            ..Choices::default()
        };
        let (got, _) = rows(&mut tx, text, &weighed, WALK_FACTOR);
        match (&want, &got) {
            (Ok(_), Err(_)) => chosen_failed += 1,
            _ if got.is_err() => {}
            _ => same(&got, "Chosen"),
        }
        // The default, the rule of step 5's gate: the rows wherever both run.
        let (got, fired) = rows(&mut tx, text, &Choices::default(), WALK_FACTOR);
        match (&want, &got) {
            (Ok(_), Err(_)) => chosen_failed += 1,
            _ if got.is_err() => {}
            _ => same(&got, "the default"),
        }
        ruled += made_joins(&fired) as u64;
        // For half the statements, drawn apart, the default at the other two factors and at
        // the factor of the table's length, and with no section of
        // `docs/sql-heuristics-plan.md` on at three factors (its section 13): the rows wherever
        // both run.
        if tuned_share.one_in(2) {
            for (choices, factor) in [
                (&as_chosen, Factor::Fixed(0)),
                (&as_chosen, Factor::Fixed(u64::MAX)),
                (&as_chosen, Factor::Measured),
                (&untuned, Factor::Fixed(0)),
                (&untuned, Factor::Fixed(WALK_FACTOR)),
                (&untuned, Factor::Fixed(u64::MAX)),
            ] {
                let (got, _) = rows(&mut tx, text, choices, factor);
                if let (Ok(_), Ok(_)) = (&want, &got) {
                    let tuning = choices.tuning;
                    same(&got, &format!("the default, {tuning:?} at {factor:?}"));
                    untuned_ran += u64::from(tuning.is_some());
                    measured_ran += u64::from(factor == Factor::Measured);
                }
            }
        }
        // With statistics, the rule widened by them (`docs/sql-heuristics-plan.md`, section
        // 8): the rows wherever both run.
        if share.one_in(3) {
            let (got, with) = rows(&mut analysed, text, &Choices::default(), WALK_FACTOR);
            match (&want, &got) {
                (Ok(_), Err(_)) => chosen_failed += 1,
                _ if got.is_err() => {}
                _ => same(&got, "the default, analysed"),
            }
            widened += (made_joins(&with) && !made_joins(&fired)) as u64;
        }
        // Each inner table a subquery in `FROM`, merged into its runs where an index then
        // answers its correlation (`docs/sql-heuristics-plan.md`, section 9).
        if wraps.one_in(3) {
            let mut wrapped = text.clone();
            for table in ["k1", "k2", "k3"] {
                wrapped = wrapped.replace(
                    &format!("FROM {table} s "),
                    &format!("FROM (SELECT * FROM {table}) s "),
                );
            }
            let (want, _) = rows(&mut tx, &wrapped, &reference, 0);
            let off = Choices {
                tuning: Some(Tuning {
                    runs: false,
                    ..Tuning::ALL
                }),
                ..Choices::default()
            };
            for (choices, how) in [(Choices::default(), "wrapped"), (off, "wrapped, off")] {
                let (got, fired) = rows(&mut tx, &wrapped, &choices, WALK_FACTOR);
                if how == "wrapped" {
                    merged_runs += (fired[Rule::FromMergedRun as usize] > 0) as u64;
                }
                match (&want, &got) {
                    (Ok(want), Ok(got)) => {
                        assert_eq!(sorted(got), sorted(want), "{wrapped}: {how}")
                    }
                    (Ok(_), Err(_)) => chosen_failed += 1,
                    _ => {}
                }
            }
        }
        for rule in drawn.must_not {
            assert_eq!(any[*rule as usize], 0, "{text}: {rule:?} fired");
        }
        if !drawn.must_not.is_empty() {
            probes += 1;
        }
        for (count, f) in fired_on.iter_mut().zip(any) {
            *count += (f > 0) as u64;
        }
    }
    eprintln!(
        "subjoin_oracle: {n} statements, {probes} probes, {failed} failed in the reference, \
         {chosen_failed} failed as chosen where it ran, {ruled} made joins by the default, \
         {widened} more analysed, {merged_runs} merged into a run; \
         fired on {:?}",
        BUILT
            .iter()
            .map(|r| (r, fired_on[*r as usize]))
            .collect::<Vec<_>>()
    );
    for rule in BUILT {
        assert!(
            fired_on[*rule as usize] > 0,
            "{rule:?} fired on no statement"
        );
    }
    assert!(ruled > 0, "the default made a join of no statement");
    assert!(widened > 0, "statistics made a join of no statement more");
    assert!(merged_runs > 0, "no subquery in FROM was merged into a run");
    eprintln!(
        "subjoin_oracle: {untuned_ran} runs with no section on, {measured_ran} at the \
         table's length"
    );
    assert!(
        untuned_ran > 0 && measured_ran > 0,
        "{untuned_ran} runs with no section on, {measured_ran} at the table's length"
    );
    facts.require("subjoin_oracle", &[]);
}

/// A statement of section 13's blocks: `k1` alone with sort keys that order every row and a
/// window of `windows.0` to `windows.0 + windows.1 - 1` rows, one or two correlated subqueries
/// in its `WHERE` or its items, and with `item`, a scalar item first.
fn section_13_drawn(
    rng: &mut Rng,
    outer: &[(&str, bool)],
    windows: (u64, u64),
    item: bool,
) -> String {
    let mut items = vec!["a.id AS r0".to_string()];
    if item {
        items.push(format!("{} AS r1", scalar_form(rng, outer)));
    }
    let mut conjuncts = Vec::new();
    for _ in 0..1 + rng.below(2) {
        match rng.below(3) {
            0 => items.push(format!("{} AS r{}", scalar_form(rng, outer), items.len())),
            _ => conjuncts.push(conjunct_form(rng, outer)),
        }
    }
    let keys = pick(
        rng,
        &["a.id", "a.x, a.id", "a.a DESC, a.id", "a.b, a.x, a.id"],
    );
    let mut text = format!("SELECT {} FROM k1 a", items.join(", "));
    if !conjuncts.is_empty() {
        text.push_str(&format!(" WHERE {}", conjuncts.join(" AND ")));
    }
    text.push_str(&format!(
        " ORDER BY {keys} LIMIT {}",
        windows.0 + rng.below(windows.1)
    ));
    text
}

/// Section 13's blocks (`docs/sql-ordered-reads-plan.md`, sections 13 and 17): see the module's
/// documentation. The statements drawn as before, at windows of 1 to 5 rows, where the select
/// item's price (`docs/sql-rule14-items-plan.md`, section 3) keeps none on these short tables;
/// then by a generator of their own, a scalar item first and windows of 5 to 10 rows, where it
/// keeps some.
#[test]
fn section_13s_blocks_give_the_references_rows() {
    let (_c, _magoi, db) = setup_tables("sql_subjoin_oracle_rule_14");
    let mut tx = db.begin().unwrap();
    proof_oracle::tables(&mut tx);
    let outer = [
        ("a.id", true),
        ("a.x", false),
        ("a.u", false),
        ("a.a", true),
        ("a.b", true),
    ];
    let reference = Choices {
        order: LoopOrder::Written,
        reads: Reads::Held,
        ..Choices::default()
    };
    let with = |in_order: InOrder| Choices {
        in_order: Some(in_order),
        ..Choices::default()
    };
    let as_it_was = with(InOrder {
        sorted_blocks: false,
        ..InOrder::ALL
    });
    let unexpected = with(InOrder {
        runs_expected: false,
        ..InOrder::ALL
    });
    let items_off = with(InOrder {
        items_sorted: false,
        ..InOrder::ALL
    });
    for (seed, count, windows, item) in [
        (0x5345_4331_3133, 200, (1, 5), false),
        (0x4954_454d_5331, 100, (5, 6), true),
    ] {
        let mut rng = Rng::new(seed);
        let (mut ran, mut made, mut chosen_failed) = (0u64, 0u64, 0u64);
        let mut items_made = 0u64;
        for _ in 0..count {
            let text = section_13_drawn(&mut rng, &outer, windows, item);
            let (want, _) = rows(&mut tx, &text, &reference, 0);
            let Ok(want) = want else {
                continue;
            };
            ran += 1;
            let mut held = |got: Result<Vec<Vec<Value>>, Error>, how: &str| match got {
                Ok(got) => assert_eq!(got, want, "{text}: {how}"),
                Err(_) => chosen_failed += 1,
            };
            for factor in [
                Factor::Fixed(0),
                Factor::Fixed(WALK_FACTOR),
                Factor::Fixed(u64::MAX),
                Factor::Measured,
            ] {
                let (got, fired) = rows(&mut tx, &text, &Choices::default(), factor);
                if factor == Factor::Fixed(0) {
                    made += u64::from(made_joins(&fired));
                    items_made += u64::from(fired[Rule::SubGrouped as usize] > 0);
                }
                held(got, &format!("as chosen at {factor:?}"));
            }
            let was = exec::order::budget::set(true);
            let (got, _) = rows(&mut tx, &text, &Choices::default(), 0);
            exec::order::budget::set(was);
            held(got, "under the one-row budget");
            let (got, fired) = rows(&mut tx, &text, &as_it_was, WALK_FACTOR);
            assert!(
                !made_joins(&fired),
                "{text}: the rule as it was made a join"
            );
            held(got, "the rule as it was");
            let (got, _) = rows(&mut tx, &text, &unexpected, WALK_FACTOR);
            held(got, "the heuristic off");
            let (got, fired) = rows(&mut tx, &text, &items_off, WALK_FACTOR);
            assert_eq!(
                fired[Rule::SubGrouped as usize],
                0,
                "{text}: an item made a join with items_sorted off"
            );
            held(got, "items_sorted off");
        }
        eprintln!(
            "subjoin_oracle, section 13, windows from {}: {ran} ran, {made} made joins, \
             {items_made} of an item, {chosen_failed} failed where the reference ran",
            windows.0
        );
        match item {
            false => assert!(ran > 150 && made > 10, "{ran} ran, {made} made joins"),
            true => assert!(
                ran > 75 && items_made > 10,
                "{ran} ran, {items_made} made joins of an item"
            ),
        }
    }
}
