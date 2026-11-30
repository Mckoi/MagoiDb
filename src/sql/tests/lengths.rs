//! A row by id priced by the table's length (`docs/sql-heuristics-plan.md`, section 4,
//! build step 3, at its gate 1's numbers): `BY_LENGTH` and `AT_RANDOM` at and between the
//! lengths measured and flat outside; the executor's factor the estimate's at each; a read
//! by id and a walk either side of the factor at 1,000,000 rows; a read's estimate and a
//! lookup's rows (rows at random, gate 1's decision 8) by the length, under `Tuning::ALL`,
//! and as before under `Tuning::NONE`. The ordered read's budget by the length is
//! `plan/order.rs`' own test.

use super::support::{Sim, plan_with, run, setup_tables};
use crate::model::tables::Tx;
use crate::sql::exec::{Factor, Span, WALK_FACTOR, by_id};
use crate::sql::plan::choose::{self, AT_RANDOM, BY_ID, BY_LENGTH, SEARCH, SEARCH_BY_LENGTH};
use crate::sql::plan::{Choices, LoopOrder, Reads, Tuning};

/// `a` (20 rows, `x` = `id % 4`) and `big` (1,000 rows, `x` = `id % 100`, `w` = `id`), an
/// index on `x` of each and one on `w`.
fn tables(name: &str) -> (impl Sized, impl Sized, Tx<Sim>) {
    let (c, magoi, db) = setup_tables(name);
    let mut tx = db.begin().unwrap();
    let rows = |n: u64, of: u64| -> String {
        (1..=n)
            .map(|i| format!("({i}, {}, {i})", i % of))
            .collect::<Vec<_>>()
            .join(", ")
    };
    for text in [
        "CREATE TABLE a (id INTEGER PRIMARY KEY, x INTEGER, w INTEGER)".to_string(),
        "CREATE INDEX a_x ON a (x)".to_string(),
        format!("INSERT INTO a VALUES {}", rows(20, 4)),
        "CREATE TABLE big (id INTEGER PRIMARY KEY, x INTEGER, w INTEGER)".to_string(),
        "CREATE INDEX big_x ON big (x)".to_string(),
        "CREATE INDEX big_w ON big (w)".to_string(),
        format!("INSERT INTO big VALUES {}", rows(1_000, 100)),
    ] {
        run(&mut tx, &text).unwrap();
    }
    (c, magoi, tx)
}

/// The `estimate:` lines of `EXPLAIN ESTIMATE <text>` under `choices`.
fn estimates(tx: &Tx<Sim>, text: &str, choices: &Choices) -> Vec<String> {
    let plan = plan_with(tx, &format!("EXPLAIN ESTIMATE {text}"), choices);
    super::support::check_text(&plan);
    (plan.to_string().lines())
        .map(str::trim)
        .filter(|l| l.starts_with("estimate:"))
        .map(str::to_string)
        .collect()
}

/// The prices at and between the lengths measured: flat below the least and past the
/// greatest, interpolated on the logarithm of the length between, never a step for one row
/// more; the executor's factor the estimate's, rounded; and as before where the section is
/// off.
#[test]
fn the_prices_by_length() {
    for (length, want) in [
        (0.0, 64.0),
        (1_000.0, 64.0),
        (300_000.0, 64.0),
        (1_000_000.0, 90.0),
        (3_000_000.0, 107.0),
        (100_000_000.0, 107.0),
        (f64::NAN, 64.0),
    ] {
        assert_eq!(BY_LENGTH.at(length), want, "{length}");
    }
    for (length, want) in [
        (1_000.0, 64.0),
        (100_000.0, 64.0),
        (300_000.0, 70.0),
        (1_000_000.0, 600.0),
        (3_000_000.0, 1_250.0),
        (10_000_000.0, 1_250.0),
    ] {
        assert_eq!(AT_RANDOM.at(length), want, "{length}");
    }
    // Between: on the logarithm, so that 2,000,000 rows lie 0.63 of the way from
    // 1,000,000 to 3,000,000.
    let between = BY_LENGTH.at(2_000_000.0);
    let t = (2.0f64.ln()) / (3.0f64.ln());
    assert!((between - (90.0 + t * 17.0)).abs() < 1e-9, "{between}");
    // Rising, and by no step: one row more moves it by less than a thousandth.
    let mut last = 0.0;
    for n in (250_000..4_000_000).step_by(50_000) {
        let at = BY_LENGTH.at(n as f64);
        assert!(at >= last, "{n}");
        assert!(BY_LENGTH.at(n as f64 + 1.0) - at < 1e-3, "{n}");
        last = at;
    }
    // The executor's factor is the estimate's, rounded.
    for n in [
        1_000, 300_000, 500_000, 1_000_000, 2_000_000, 3_000_000, 9_000_000,
    ] {
        assert_eq!(
            choose::factor(n),
            BY_LENGTH.at(n as f64).round() as u64,
            "{n}"
        );
        assert_eq!(Factor::Measured.at(n), choose::factor(n), "{n}");
        assert_eq!(Factor::Fixed(WALK_FACTOR).at(n), WALK_FACTOR, "{n}");
        assert_eq!(
            choose::by_id(Tuning::ALL, n as f64),
            choose::factor(n) as f64,
            "{n}"
        );
        // Off: the one number of before.
        assert_eq!(choose::by_id(Tuning::NONE, n as f64), BY_ID);
        assert_eq!(choose::at_random(Tuning::NONE, n as f64), BY_ID);
    }
    assert_eq!(choose::factor(1_000), WALK_FACTOR);
}

/// The executor's choice either side of the factor at 1,000,000 rows (90): 11,111 ids
/// spread over the table read by id, 11,112 walked; at 300,000 rows (64) as before.
#[test]
fn the_executor_reads_by_the_factor_of_the_length() {
    let spread = |n: u64, length: u64| {
        let mut span = Span::default();
        span.take(1);
        span.take(length - 1);
        let factor = Factor::Measured.at(length);
        by_id(n, span.walked(length, factor), factor)
    };
    assert!(spread(11_111, 1_000_000));
    assert!(!spread(11_112, 1_000_000));
    // At 300,000 rows the factor is 64: 4,687 by id, 4,688 walked.
    assert!(spread(4_687, 300_000));
    assert!(!spread(4_688, 300_000));
    // A test's factors force each read at any length.
    let forced = |n: u64, factor: Factor| {
        let mut span = Span::default();
        span.take(1);
        span.take(999_999);
        let f = factor.at(1_000_000);
        by_id(n, span.walked(1_000_000, f), f)
    };
    assert!(forced(500_000, Factor::Fixed(0)));
    assert!(!forced(1, Factor::Fixed(u64::MAX)));
}

/// The estimate by the length: a read of `big_x` gathering 10 rows costs a search (by the
/// length too, section 5's: 130 at 1,000,000 rows) and 10 rows by id at the length's price
/// (90 at 1,000,000 rows, 101 at 2,000,000, 107 at 3,000,000), 100 and 64 each where the
/// sections are off; and a lookup of `big` for each of `a`'s 20 rows reads 10 rows at
/// random each (600 at 1,000,000 rows), 64 each where it is off.
#[test]
fn the_estimate_prices_by_the_length() {
    let (_c, _magoi, tx) = tables("sql_lengths_estimate");
    let given = |lengths: Vec<u64>, tuning: Tuning| Choices {
        lengths: Some(lengths),
        tuning: Some(tuning),
        ..Choices::default()
    };
    let point = "SELECT * FROM big WHERE x = 5";
    let search = |length: f64| SEARCH_BY_LENGTH.at(length);
    for (length, tuning, cost) in [
        (1_000_000, Tuning::ALL, 130.0 + 10.0 * 90.0),
        (1_000_000, Tuning::NONE, SEARCH + 10.0 * 64.0),
        (
            2_000_000,
            Tuning::ALL,
            search(2e6) + 10.0 * BY_LENGTH.at(2e6).round(),
        ),
        (3_000_000, Tuning::ALL, 750.0 + 10.0 * 107.0),
        (100_000, Tuning::ALL, 75.0 + 10.0 * 64.0),
    ] {
        let want = format!(
            "estimate: 10 rows read (guessed), 10 kept, cost {}",
            cost.ceil() as u64
        );
        assert_eq!(
            estimates(&tx, point, &given(vec![length], tuning)),
            [want],
            "{length} {tuning:?}"
        );
    }
    // The section is off under lengths a test gives, unless it gives the tuning too.
    let off = Choices {
        lengths: Some(vec![1_000_000]),
        ..Choices::default()
    };
    assert_eq!(off.tuned(), Tuning::NONE);
    assert_eq!(Choices::default().tuned(), Tuning::ALL);
    assert_eq!(
        estimates(&tx, point, &off),
        ["estimate: 10 rows read (guessed), 10 kept, cost 740"]
    );
    // A lookup's rows are rows at random: 20 outer rows, each 10 rows of `big` by its
    // index on `x`, a search and 10 rows at 600 at 1,000,000 rows; 64 where off.
    let join = "SELECT * FROM a JOIN big ON big.x = a.x";
    let lookups = |tuning: Tuning| Choices {
        order: LoopOrder::Given(vec![0, 1]),
        reads: Reads::Lookups,
        lengths: Some(vec![20, 1_000_000]),
        tuning: Some(tuning),
        ..Choices::default()
    };
    for (tuning, search, per) in [(Tuning::ALL, 130.0, 600.0), (Tuning::NONE, SEARCH, 64.0)] {
        let lines = estimates(&tx, join, &lookups(tuning));
        let step = (lines.iter())
            .find(|l| l.starts_with("estimate: for 20 outer rows"))
            .unwrap_or_else(|| panic!("{lines:?}"));
        let cost = 20.0 * (search + 10.0 * per);
        assert!(
            step.ends_with(&format!("cost {}", cost as u64)),
            "{tuning:?}: {step}"
        );
    }
    // The lookup's price against holding: at 1,000,000 rows, 20 outer rows, a lookup each
    // (122,600, and `a`'s scan, 20) is still cheaper than reading `big` once and trying
    // every row (1,000,000 and 0.3 for each of 20,000,000 pairs).
    let chosen = Choices {
        lengths: Some(vec![20, 1_000_000]),
        tuning: Some(Tuning::ALL),
        ..Choices::default()
    };
    let lines = estimates(&tx, join, &chosen);
    assert_eq!(
        lines,
        [
            "estimate: 20 rows read (guessed), 20 kept, cost 20",
            "estimate: for 20 outer rows, 10 rows read each (guessed), 10 kept, cost 122600",
            "estimate: 200 rows, cost 122620",
        ]
    );
}
