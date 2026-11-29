//! The writer of a plan's text held against the parser and the binder, which were
//! written apart from it (`docs/sql-explain-plan.md`, section 11, `explain_round`): for
//! `model`'s random typed expressions `E` over its table, the text `W` that the plan of
//! `SELECT E AS x FROM m` writes for its output is planned again as `SELECT W AS x FROM
//! m`; that plan writes `W` again, and the two statements give the same rows or the
//! same error. An expression whose text holds a constant cut short, a NaN or an
//! infinity, or a control character, which do not read back, is skipped and counted.
//!
//! This holds the names, the parentheses, the collations, the literals and a `LIKE`'s
//! pattern written back, over what `model` generates: no subquery, no aggregate.
//! `EXPLAIN_ROUND_SEED=<n>` runs that seed alone and `EXPLAIN_ROUND_N=<n>` that many
//! expressions a seed.

use super::model::{self, Gen};
use super::support::{Sim, setup_tables};
use crate::model::tables::{Tx, Value};
use crate::sql::{self, Error, Params};
use crate::test_support::Rng;

/// The text `W` of `SELECT <expression> AS x FROM m`'s output, from its plan's
/// `output:` line.
fn written(tx: &Tx<Sim>, expression: &str) -> Result<String, Error> {
    let text = format!("SELECT {expression} AS x FROM m");
    let prepared = sql::prepare(&text)?;
    let plan = sql::create_plan(tx, &prepared, &Params::new())?;
    let lines = sql::explain::lines(&plan.0, false);
    let output = (lines.iter())
        .find_map(|line| line.strip_prefix("output: x "))
        .unwrap_or_else(|| panic!("{text}: no output line in {lines:?}"));
    let (_, w) = output
        .split_once(" = ")
        .unwrap_or_else(|| panic!("{text}: {output}"));
    Ok(w.to_string())
}

/// What `SELECT <expression> AS x FROM m` gives: its rows, or its error with no span,
/// since the two texts differ.
fn outcome(tx: &mut Tx<Sim>, expression: &str) -> Result<Vec<Vec<Value>>, String> {
    let text = format!("SELECT {expression} AS x FROM m");
    let prepared = sql::prepare(&text).map_err(|err| format!("{err:?}"))?;
    match sql::execute(tx, &prepared, &Params::new()) {
        Ok(result) => Ok(result.rows().to_vec()),
        Err(Error::Evaluation { what, .. }) => Err(format!("Evaluation {what}")),
        Err(err) => panic!("{text}: {err:?}"),
    }
}

/// Whether `w` holds what does not read back: a constant cut short, a NaN or an
/// infinity, a control character.
fn does_not_read_back(w: &str) -> bool {
    w.contains("'...") || w.contains("NaN") || w.contains("inf") || w.contains("\\u{")
}

/// Runs `n` expressions of `seed`: how many were held to their text, how many skipped,
/// and how many lost a NULL's type.
fn round(seed: u64, n: usize) -> (usize, usize, usize) {
    let name = format!("sql_explain_round_{seed}");
    let (_c, _magoi, db) = setup_tables(&name);
    let mut rng = Rng::new(seed);
    let mut tx = db.begin().unwrap();
    let rows = model::rows(&mut rng, 14);
    model::setup(&mut tx, &rows);
    let (mut held, mut skipped, mut typed_null) = (0, 0, 0);
    for _ in 0..n {
        let mut g = Gen { rng: &mut rng };
        let ty = g.any_type();
        let mut e = g.of(ty, 4);
        let mut expression = String::new();
        model::write(&mut e, &mut expression);
        let w = written(&tx, &expression).unwrap_or_else(|err| panic!("{expression}: {err:?}"));
        if does_not_read_back(&w) {
            skipped += 1;
            continue;
        }
        let again = match written(&tx, &w) {
            Ok(again) => again,
            // A NULL folded from a typed expression is written `NULL`, its type not in
            // the plan: an operand that needs a type is then refused.
            Err(Error::Type { .. }) if w.contains("NULL") => {
                typed_null += 1;
                continue;
            }
            Err(err) => panic!("E: {expression}\nW: {w}\nW does not plan: {err:?}"),
        };
        assert_eq!(again, w, "E: {expression}");
        let want = outcome(&mut tx, &expression);
        let got = outcome(&mut tx, &w);
        assert_eq!(got, want, "E: {expression}\nW: {w}");
        held += 1;
    }
    (held, skipped, typed_null)
}

#[test]
fn the_text_of_an_expression_plans_to_itself() {
    let n = std::env::var("EXPLAIN_ROUND_N")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(600);
    let seeds: Vec<u64> = match std::env::var("EXPLAIN_ROUND_SEED") {
        Ok(seed) => vec![seed.parse().expect("a seed")],
        Err(_) => vec![301, 302, 303],
    };
    for seed in seeds {
        let (held, skipped, typed_null) = round(seed, n);
        eprintln!(
            "explain_round: seed {seed}, {held} held, {skipped} skipped, {typed_null} typed NULLs of {n}"
        );
        // Most expressions read back: a skip is a constant the generator rarely makes.
        assert!(held * 10 > n * 9, "seed {seed}: {held} held of {n}");
    }
}
