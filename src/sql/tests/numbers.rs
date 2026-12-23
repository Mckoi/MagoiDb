//! A count of a range, and the index by cost (`docs/sql-counts-plan.md`): which ranges are
//! counted (section 4) by `note`'s count of counts; the candidates and the pick (section
//! 6); one pick, costed and planned; a join's estimate with counts, each row of section 8's
//! table worked out by hand in both orders of the two tables; and `EXPLAIN ESTIMATE`'s word
//! `counted`. The numbers are worked out from the plan's rules and the constants
//! (`SEARCH` 100, `BY_ID` 10, `TRY` 0.3, a value a tenth of a table's rows).

use super::support::{Sim, plan_with, run, setup_tables};
use crate::model::tables::Tx;
use crate::sql::exec::note;
use crate::sql::plan::choose::{COUNTED_RANGES, COUNTED_ROWS};
use crate::sql::plan::{
    Access, Choices, Counts, Ids, LoopOrder, NewReads, Node, Pick, Reading, Reads, Tuning,
};

/// `a` (20 rows, `x` = `id % 4`, `v` = `id`) with an index on `x` and one on `v`; `b` (12
/// rows, `x` = `id % 6`) with an index on `x`; `big` of [`COUNTED_ROWS`] rows and `short` of
/// one row fewer, each `x` = `id % 100` with an index on `x`; and `wide` and `narrow`, as
/// long and as `big` and `short`, with an index on `(x, v)` too, a second candidate; and
/// `o`, as `big`, with an index on `x`, one on `v` and one on `(x, v)`.
fn tables(name: &str) -> (impl Sized, impl Sized, Tx<Sim>) {
    let (c, engine, db) = setup_tables(name);
    let mut tx = db.begin().unwrap();
    let rows = |n: u64, of: u64| -> String {
        (1..=n)
            .map(|i| format!("({i}, {}, {i})", i % of))
            .collect::<Vec<_>>()
            .join(", ")
    };
    for text in [
        "CREATE TABLE a (id INTEGER PRIMARY KEY, x INTEGER, v INTEGER)".to_string(),
        "CREATE INDEX a_x ON a (x)".to_string(),
        "CREATE INDEX a_v ON a (v)".to_string(),
        format!("INSERT INTO a VALUES {}", rows(20, 4)),
        "CREATE TABLE b (id INTEGER PRIMARY KEY, x INTEGER, v INTEGER)".to_string(),
        "CREATE INDEX b_x ON b (x)".to_string(),
        format!("INSERT INTO b VALUES {}", rows(12, 6)),
        "CREATE TABLE big (id INTEGER PRIMARY KEY, x INTEGER, v INTEGER)".to_string(),
        "CREATE INDEX big_x ON big (x)".to_string(),
        format!("INSERT INTO big VALUES {}", rows(COUNTED_ROWS, 100)),
        "CREATE TABLE short (id INTEGER PRIMARY KEY, x INTEGER, v INTEGER)".to_string(),
        "CREATE INDEX short_x ON short (x)".to_string(),
        format!("INSERT INTO short VALUES {}", rows(COUNTED_ROWS - 1, 100)),
        "CREATE TABLE wide (id INTEGER PRIMARY KEY, x INTEGER, v INTEGER)".to_string(),
        "CREATE INDEX wide_x ON wide (x)".to_string(),
        "CREATE INDEX wide_xv ON wide (x, v)".to_string(),
        format!("INSERT INTO wide VALUES {}", rows(COUNTED_ROWS, 100)),
        "CREATE TABLE narrow (id INTEGER PRIMARY KEY, x INTEGER, v INTEGER)".to_string(),
        "CREATE INDEX narrow_x ON narrow (x)".to_string(),
        "CREATE INDEX narrow_xv ON narrow (x, v)".to_string(),
        format!("INSERT INTO narrow VALUES {}", rows(COUNTED_ROWS - 1, 100)),
        "CREATE TABLE o (id INTEGER PRIMARY KEY, x INTEGER, v INTEGER)".to_string(),
        "CREATE INDEX o_x ON o (x)".to_string(),
        "CREATE INDEX o_v ON o (v)".to_string(),
        "CREATE INDEX o_xv ON o (x, v)".to_string(),
        format!("INSERT INTO o VALUES {}", rows(COUNTED_ROWS, 100)),
    ] {
        run(&mut tx, &text).unwrap();
    }
    (c, engine, tx)
}

/// The ranges counted when `text` is planned under `choices`.
fn counted(tx: &Tx<Sim>, text: &str, choices: &Choices) -> u64 {
    note::counts();
    plan_with(tx, text, choices);
    note::counts()
}

/// Every range counted, whatever the tables' lengths, the loops in `order`.
fn always_in(order: &[usize]) -> Choices {
    Choices {
        order: LoopOrder::Given(order.to_vec()),
        counts: Some(Counts::Always),
        ..Choices::default()
    }
}

/// The lines of `EXPLAIN ESTIMATE <text>` under `choices`, each plan's text checked.
fn explained(tx: &Tx<Sim>, text: &str, choices: &Choices) -> Vec<String> {
    let plan = plan_with(tx, &format!("EXPLAIN ESTIMATE {text}"), choices);
    super::support::check_text(&plan);
    plan.to_string().lines().map(str::to_string).collect()
}

/// The index each step of `text`'s join reads over its own conjuncts, in the order of the
/// loops (`None` for a scan or a lookup).
fn step_indexes(tx: &Tx<Sim>, text: &str, choices: &Choices) -> Vec<Option<String>> {
    let Node::Join { steps, .. } = plan_with(tx, text, choices).0 else {
        panic!("not a join: {text}");
    };
    (steps.iter())
        .map(|s| match &s.read {
            Reading::Held {
                access: Access::Index { index, .. },
                ..
            } => Some(index.clone()),
            _ => None,
        })
        .collect()
}

/// Section 4, each rule by the ranges counted, as the counts plan had them, the heuristics
/// plan's sections off (`Tuning::NONE`; its section 5 counts by a count's price, its
/// `which_candidates_are_counted_by_price`): a table of [`COUNTED_ROWS`] rows is counted
/// and one a row shorter is not; a candidate of [`COUNTED_RANGES`] ranges is, and one of a
/// range more is not; a unique index with a point on every column never is; nor the
/// reference, nor a plan under an order, reads or lengths a test gives, unless it gives the
/// counts too.
#[test]
fn which_ranges_are_counted() {
    let (_c, _magoi, tx) = tables("sql_numbers_which");
    let chosen = Choices {
        tuning: Some(Tuning::NONE),
        ..Choices::default()
    };
    // Rule 2: one row short of `COUNTED_ROWS` and at it.
    let both = "SELECT * FROM big JOIN short ON short.v = big.v WHERE big.x = 5 AND short.x = 5";
    assert_eq!(counted(&tx, both, &chosen), 1);
    // `Counts::Always` drops rule 2.
    let always = Choices {
        counts: Some(Counts::Always),
        ..chosen.clone()
    };
    assert_eq!(counted(&tx, both, &always), 2);
    // Rule 3: `COUNTED_RANGES` ranges, and one more.
    let list = |n: usize| (0..n).map(|i| i.to_string()).collect::<Vec<_>>().join(", ");
    let ranges = |n: usize| {
        format!(
            "SELECT * FROM big JOIN short ON short.v = big.v WHERE big.x IN ({})",
            list(n)
        )
    };
    assert_eq!(
        counted(&tx, &ranges(COUNTED_RANGES), &chosen),
        COUNTED_RANGES as u64
    );
    assert_eq!(counted(&tx, &ranges(COUNTED_RANGES + 1), &chosen), 0);
    // Rule 4: a unique index with a point on every column.
    let key = "SELECT * FROM big JOIN short ON short.v = big.v WHERE big.id = 5";
    assert_eq!(counted(&tx, key, &always), 0);
    // Rule 5: the reference, an order given, reads given, lengths given; and an order
    // given with the counts given too.
    let reference = Choices {
        order: LoopOrder::Given(vec![0, 1]),
        reads: Reads::Held,
        ..Choices::default()
    };
    assert_eq!(counted(&tx, both, &reference), 0);
    let reference_always = Choices {
        counts: Some(Counts::Always),
        ..reference
    };
    assert_eq!(counted(&tx, both, &reference_always), 0);
    // An uncorrelated subquery of `big` of one candidate, counted by default.
    let sub = "SELECT * FROM big JOIN short ON short.v = big.v WHERE short.x = 5 \
               AND EXISTS (SELECT 1 FROM big AS i WHERE i.x = 7)";
    for given in [
        Choices {
            order: LoopOrder::Given(vec![1, 0]),
            ..Choices::default()
        },
        Choices {
            order: LoopOrder::Written,
            ..Choices::default()
        },
        Choices {
            reads: Reads::Lookups,
            ..Choices::default()
        },
        Choices {
            lengths: Some(vec![COUNTED_ROWS, COUNTED_ROWS]),
            ..Choices::default()
        },
    ] {
        assert_eq!(counted(&tx, both, &given), 0, "{given:?}");
        // Nor inside a subquery, whose choices drop the order and the lengths given
        // (found by the second review).
        assert_eq!(counted(&tx, sub, &given), 0, "{given:?}");
    }
    assert_eq!(counted(&tx, both, &always_in(&[1, 0])), 2);
    assert_eq!(counted(&tx, sub, &chosen), 1);
    assert_eq!(counted(&tx, sub, &always_in(&[1, 0])), 2);
}

/// Section 6 in a join: two indexes that each answer a point of `a`, `a_x` (5 rows) first
/// by the rule and `a_v` (1 row) by cost; the rule's where the table is not counted, and
/// each candidate under `Pick::Nth`. The estimate costs the pick the plan reads
/// (`join::read` asserts it of every plan).
#[test]
fn a_join_picks_its_tables_read_by_cost() {
    let (_c, _magoi, tx) = tables("sql_numbers_join_pick");
    let text = "SELECT * FROM a JOIN b ON b.id = a.id WHERE a.x = 1 AND a.v = 5";
    // Long enough that 5 rows by id cost more than 1: the counts are the tables'.
    let a_first = |pick: Pick, counts: Counts| Choices {
        order: LoopOrder::Given(vec![0, 1]),
        reads: Reads::Lookups,
        lengths: Some(vec![100_000, 100_000]),
        counts: Some(counts),
        pick: Some(pick),
        ..Choices::default()
    };
    let read_of_a = |choices: &Choices| step_indexes(&tx, text, choices)[0].clone();
    assert_eq!(
        read_of_a(&a_first(Pick::Chosen, Counts::Always)).as_deref(),
        Some("a_v")
    );
    assert_eq!(
        read_of_a(&a_first(Pick::Chosen, Counts::Never)).as_deref(),
        Some("a_x")
    );
    assert_eq!(
        read_of_a(&a_first(Pick::Rule, Counts::Always)).as_deref(),
        Some("a_x")
    );
    assert_eq!(
        read_of_a(&a_first(Pick::Nth(1), Counts::Never)).as_deref(),
        Some("a_v")
    );
    // The last where there are fewer.
    assert_eq!(
        read_of_a(&a_first(Pick::Nth(5), Counts::Never)).as_deref(),
        Some("a_v")
    );
    // Under the default choices `a` is short, and read by the rule: held after `b` since the
    // heuristics plan's step 6 (`docs/sql-heuristics-plan.md`, section 7: holding `b`'s 12
    // rows costs more than holding `a`'s 5), where before, at a tie, it came first.
    assert_eq!(
        step_indexes(&tx, text, &Choices::default()),
        [None, Some("a_x".to_string())]
    );
    // The estimate takes the count of the pick: 1 row of `a`, `SEARCH` and `BY_ID`.
    let lines = explained(&tx, text, &a_first(Pick::Chosen, Counts::Always));
    assert!(
        lines.contains(&"    estimate: 1 rows read (counted), 1 kept, cost 110".to_string()),
        "{lines:#?}"
    );
}

/// Section 8's table, each row in both orders of the two tables, by the lines of `EXPLAIN
/// ESTIMATE` (each step's rows passed on for each outer row, `kept`) with every range
/// counted. `a.x = 1` holds 5 rows of `a`, the copy `b.x = 1` 2 rows of `b`: 10 rows joined,
/// the count standing for the point and the equality weighing 1 at the second table,
/// whichever it is. With two points, 10 and 4 rows, the equality weighs a half: 20. A bound
/// (`a.x > 2`, 5 rows; `b.x > 2`, 6) changes no rows passed on at the second table: there
/// it weighs as without a count.
#[test]
fn a_joins_estimate_with_counts() {
    let (_c, _magoi, tx) = tables("sql_numbers_section_8");
    let point = "SELECT * FROM a JOIN b ON a.x = b.x WHERE a.x = 1";
    // `a` first: its count stands for `a.x = 1`; then `b`'s, for the copy, the equality 1.
    // `a` read 100 + 20 (its length, less than 5 by id); `b` held, 100 + 12, and 0.3 for
    // each of its 2 rows against each of 5 outer rows.
    assert_eq!(
        explained(&tx, point, &always_in(&[0, 1])),
        [
            "join",
            "  search a",
            "    index a_x: x = 1",
            "    ids: sorted",
            "    estimate: 5 rows read (counted), 5 kept, cost 120",
            "  hold b",
            "    index b_x: x = 1",
            "    joining: a.x = b.x",
            "    estimate: for 5 outer rows, 2 rows held (counted), 2 kept, cost 115",
            "  estimate: 10 rows, cost 235",
            "output: id INTEGER = a.id, x INTEGER = a.x, v INTEGER = a.v, id INTEGER = b.id, \
             x INTEGER = b.x, v INTEGER = b.v",
        ]
    );
    // `b` first: its count stands for the copy; then `a`'s, for the written condition,
    // whose family is at the table read before, the equality 1.
    assert_eq!(
        explained(&tx, point, &always_in(&[1, 0])),
        [
            "join",
            "  search b",
            "    index b_x: x = 1",
            "    ids: sorted",
            "    estimate: 2 rows read (counted), 2 kept, cost 112",
            "  hold a",
            "    index a_x: x = 1",
            "    joining: a.x = b.x",
            "    estimate: for 2 outer rows, 5 rows held (counted), 5 kept, cost 123",
            "  estimate: 10 rows, cost 235",
            "output: id INTEGER = a.id, x INTEGER = a.x, v INTEGER = a.v, id INTEGER = b.id, \
             x INTEGER = b.x, v INTEGER = b.v",
        ]
    );
    // Two points: the equality weighs a half at the second table, of whichever order.
    let points = "SELECT * FROM a JOIN b ON a.x = b.x WHERE a.x IN (1, 2)";
    let kept = |order: &[usize]| -> Vec<String> {
        (explained(&tx, points, &always_in(order)).into_iter())
            .filter(|l| l.trim_start().starts_with("estimate:"))
            .collect()
    };
    assert_eq!(
        kept(&[0, 1]),
        [
            "    estimate: 10 rows read (counted), 10 kept, cost 220",
            "    estimate: for 10 outer rows, 4 rows held (counted), 2 kept, cost 224",
            "  estimate: 20 rows, cost 444",
        ]
    );
    assert_eq!(
        kept(&[1, 0]),
        [
            "    estimate: 4 rows read (counted), 4 kept, cost 212",
            "    estimate: for 4 outer rows, 10 rows held (counted), 5 kept, cost 232",
            "  estimate: 20 rows, cost 444",
        ]
    );
    // A bound: the count is the read's and the rows held, and the rows passed on are the
    // length (12, 20) by the equality's share (a half: `a.x`'s 2 values against `b.x`'s
    // 1.2), the copy weighing 1.
    let bound = "SELECT * FROM a JOIN b ON a.x = b.x WHERE a.x > 2";
    let kept = |order: &[usize]| -> Vec<String> {
        (explained(&tx, bound, &always_in(order)).into_iter())
            .filter(|l| l.trim_start().starts_with("estimate:"))
            .collect()
    };
    assert_eq!(
        kept(&[0, 1]),
        [
            "    estimate: 5 rows read (counted), 5 kept, cost 120",
            "    estimate: for 5 outer rows, 6 rows held (counted), 6 kept, cost 121",
            "  estimate: 30 rows, cost 241",
        ]
    );
    assert_eq!(
        kept(&[1, 0]),
        [
            "    estimate: 6 rows read (counted), 6 kept, cost 112",
            "    estimate: for 6 outer rows, 5 rows held (counted), 10 kept, cost 129",
            "  estimate: 60 rows, cost 241",
        ]
    );
}

/// `EXPLAIN` writes no number, so a count changes nothing of it where the pick stays: the
/// same lines under every count; and under the default choices the suite's short tables
/// are not counted, their `estimate:` lines `guessed`. With lookups kept by their values
/// (`docs/sql-new-reads-plan.md`, section 6) the same: they are kept only on values analysed
/// (that plan's gate 1), and these tables are not.
#[test]
fn explain_is_as_it_was() {
    let (_c, _magoi, tx) = tables("sql_numbers_explain");
    let text = "SELECT * FROM a JOIN b ON a.x = b.x WHERE a.x = 1";
    let lines = |prefix: &str, choices: &Choices| -> Vec<String> {
        let plan = plan_with(&tx, &format!("{prefix} {text}"), choices);
        plan.to_string().lines().map(str::to_string).collect()
    };
    let unkept = Choices {
        new_reads: Some(NewReads {
            kept: false,
            ..NewReads::ALL
        }),
        ..Choices::default()
    };
    let never = Choices {
        counts: Some(Counts::Never),
        ..unkept.clone()
    };
    let always = Choices {
        counts: Some(Counts::Always),
        ..unkept.clone()
    };
    assert_eq!(lines("EXPLAIN", &always), lines("EXPLAIN", &never));
    assert_eq!(lines("EXPLAIN", &unkept), lines("EXPLAIN", &never));
    let kept_never = Choices {
        counts: Some(Counts::Never),
        ..Choices::default()
    };
    assert_eq!(lines("EXPLAIN", &kept_never), lines("EXPLAIN", &never));
    let estimated = lines("EXPLAIN ESTIMATE", &Choices::default());
    assert!(
        estimated.iter().any(|l| l.contains("(guessed)"))
            && !estimated.iter().any(|l| l.contains("(counted)")),
        "{estimated:#?}"
    );
}

/// The lengths and counts a plan of one table reads (`docs/sql-counts-plan.md`, section 5):
/// with one candidate, nothing, as before; with two, its length, and on a table of
/// `COUNTED_ROWS` rows a count of each candidate's range, a row shorter none; under
/// `EXPLAIN ESTIMATE` the length, and the pick's count where the table is counted.
#[test]
fn what_a_plan_of_one_table_reads() {
    let (_c, _magoi, mut tx) = tables("sql_numbers_one_reads");
    // `p`, as `big`, with one index, on `(x, v)`.
    for text in [
        "CREATE TABLE p (id INTEGER PRIMARY KEY, x INTEGER, v INTEGER)".to_string(),
        "CREATE INDEX p_xv ON p (x, v)".to_string(),
        "INSERT INTO p SELECT id, x, v FROM big".to_string(),
    ] {
        run(&mut tx, &text).unwrap();
    }
    note::take();
    let reads = |text: &str| {
        note::lengths();
        note::counts();
        crate::sql::create_plan(
            &tx,
            &crate::sql::prepare(text).unwrap(),
            &crate::sql::Params::new(),
        )
        .unwrap();
        (note::lengths(), note::counts(), note::take())
    };
    assert_eq!(reads("SELECT * FROM big WHERE x = 5"), (0, 0, (0, 0)));
    // `narrow`, a row short of `COUNTED_ROWS`, counted as `wide` is: a count of an INTEGER
    // column of either index costs 0.8 of a search of 11, within its length four times
    // (`docs/sql-heuristics-plan.md`, section 5).
    assert_eq!(reads("SELECT * FROM narrow WHERE x = 5"), (1, 2, (0, 0)));
    assert_eq!(reads("SELECT * FROM wide WHERE x = 5"), (1, 2, (0, 0)));
    assert_eq!(
        reads("EXPLAIN ESTIMATE SELECT * FROM big WHERE x = 5"),
        (1, 1, (0, 0))
    );
    assert_eq!(
        reads("EXPLAIN ESTIMATE SELECT * FROM short WHERE x = 5"),
        (1, 1, (0, 0))
    );
    // A write's read, as a query's.
    assert_eq!(reads("DELETE FROM wide WHERE x = 5"), (1, 2, (0, 0)));
    assert_eq!(reads("UPDATE narrow SET v = 0 WHERE x = 5"), (1, 2, (0, 0)));
    // Keys and a `LIMIT`: one candidate that holds them and no index read whole for them is
    // two reads, in its order and sorted, weighed by the heuristics plan's section 6 margin,
    // so that a plan and its `EXPLAIN ESTIMATE` agree: its length and its count (a plan its
    // step 5 moved; before it such a plan had nothing to weigh and read nothing, the counts
    // plan's second review); without the section, nothing; one index that is a candidate
    // and, read whole, holds them too is two reads, weighed.
    assert_eq!(
        reads("SELECT * FROM p WHERE x = 5 ORDER BY v LIMIT 2"),
        (1, 1, (0, 0))
    );
    let unmargined = Choices {
        tuning: Some(Tuning {
            ordered: false,
            ..Tuning::ALL
        }),
        ..Choices::default()
    };
    note::lengths();
    note::counts();
    plan_with(
        &tx,
        "SELECT * FROM p WHERE x = 5 ORDER BY v LIMIT 2",
        &unmargined,
    );
    assert_eq!((note::lengths(), note::counts()), (0, 0));
    assert_eq!(
        reads("SELECT * FROM big WHERE x > 5 ORDER BY x LIMIT 2"),
        (1, 1, (0, 0))
    );
}

/// The pick by cost of one table (section 6): `a_v` (1 row) over `a_x` (5) where reading
/// 5 rows by id costs more, `a_x` over `a_v`'s 17 of `v > 3`; a tie to the rule, `a_x`, where
/// both reads cost the table's length; a correlated subquery left in the filter tipping a
/// tie, its run paid for each row the read gathers; a made read by the rule, nothing
/// counted; and `EXPLAIN ESTIMATE`'s count.
#[test]
fn one_table_picks_its_read_by_cost() {
    let (_c, _magoi, tx) = tables("sql_numbers_one_pick");
    let index_of = |text: &str, choices: &Choices| match plan_with(&tx, text, choices).0 {
        Node::Query {
            access: Access::Index { index, .. },
            ..
        } => index,
        other => panic!("{text}: {other:?}"),
    };
    let long = Choices {
        lengths: Some(vec![100_000]),
        counts: Some(Counts::Always),
        pick: Some(Pick::Chosen),
        ..Choices::default()
    };
    assert_eq!(
        index_of("SELECT * FROM a WHERE x = 1 AND v = 5", &long),
        "a_v"
    );
    assert_eq!(
        index_of("SELECT * FROM a WHERE x = 1 AND v > 3", &long),
        "a_x"
    );
    // The rule, uncounted, and under `Pick::Rule`.
    let rule = Choices {
        pick: Some(Pick::Rule),
        ..long.clone()
    };
    assert_eq!(
        index_of("SELECT * FROM a WHERE x = 1 AND v = 5", &rule),
        "a_x"
    );
    // At its own length of 20 rows, 5 rows by id cost the table, and so do 2: a tie,
    // with the slots read not priced. Priced (`docs/sql-new-reads-plan.md`, section 2), `a_v`
    // reads 2 slots and `a_x` 5: the tie broken.
    // (Both together, that plan's section 11, off: it would read less than either.)
    let one_index = NewReads {
        merged: false,
        ..NewReads::ALL
    };
    let priced = Choices {
        counts: Some(Counts::Always),
        new_reads: Some(one_index),
        ..Choices::default()
    };
    let tie = "SELECT * FROM a WHERE x = 1 AND v > 18";
    assert_eq!(index_of(tie, &priced), "a_v");
    let always = Choices {
        new_reads: Some(NewReads {
            slots: false,
            ..one_index
        }),
        ..priced.clone()
    };
    assert_eq!(index_of(tie, &always), "a_x");
    // A correlated `EXISTS` left in the filter, run for each row gathered that the other
    // conjunct keeps, by its share: a quarter of 5 through `a_x`, a half of 2 through `a_v`.
    // Under `Rewrites::Merges`, where the `EXISTS` is run for each row, not made a join
    // (`docs/sql-subquery-joins-plan.md`, section 18).
    let tipped =
        "SELECT * FROM a WHERE x = 1 AND v > 18 AND EXISTS (SELECT 1 FROM b WHERE b.v = a.id)";
    let runs = Choices {
        rewrites: crate::sql::plan::Rewrites::Merges,
        ..always.clone()
    };
    assert_eq!(index_of(tipped, &runs), "a_v");
    // A made read: nothing counted, though two indexes take its constants, its index by
    // the rule.
    let made = "SELECT * FROM a WHERE x = (SELECT max(x) FROM b) AND v = 5 AND id > 0";
    assert_eq!(counted(&tx, made, &always), 0);
    assert!(
        matches!(plan_with(&tx, made, &always).0, Node::Query { access: Access::Made { ref index, .. }, .. } if index == "a_x"),
        "{made}"
    );
    // `EXPLAIN ESTIMATE`: 1 row read of `a_v` by id, a search, 110; kept the row the
    // count gives times `x = 1`'s share, a ten-thousandth, rounded up.
    let lines = explained(&tx, "SELECT * FROM a WHERE x = 1 AND v = 5", &long);
    assert_eq!(
        lines,
        [
            "search a",
            "  index a_v: v = 5",
            "  filter: x = 1",
            "  estimate: 1 rows read (counted), 1 kept, cost 110",
            "output: id INTEGER = id, x INTEGER = x, v INTEGER = v",
        ]
    );
}

/// The plan of `text` under `choices`: its index, or `scan`, and its ids.
fn read_of(tx: &Tx<Sim>, text: &str, choices: &Choices) -> (String, Ids) {
    match plan_with(tx, text, choices).0 {
        Node::Query {
            access: Access::Index { index, ids, .. },
            ..
        } => (index, ids),
        Node::Query {
            access: Access::Scan,
            ..
        } => ("scan".to_string(), Ids::Any),
        other => panic!("{text}: {other:?}"),
    }
}

/// Section 7 on `o`, of `COUNTED_ROWS` rows and so counted: `v`'s index read whole in its
/// order where it costs less than `x`'s read sorted, is within the executor's budget
/// (`n / 10` rows by id) and, by the heuristics plan's section 6, within its margin, with
/// its budget and fallback; sorted where it costs more though within the budget, where the
/// margin turns it away, and where it costs less but past the budget; a candidate that
/// holds the order under its fixed column; one past the budget read sorted; no `WHERE`
/// index, as before; and the rule's where the table is not counted.
#[test]
fn the_index_that_holds_the_order() {
    let (_c, _magoi, tx) = tables("sql_numbers_order");
    let chosen = Choices::default();
    let ordered = |index: &str| (index.to_string(), Ids::InIndexOrder);
    let sorted = |index: &str| (index.to_string(), Ids::Sorted);
    // `x > 40` keeps 590 rows: `o_x` sorted costs 11 + 1,000 (590 by id past the length);
    // `o_v` in order is expected to read 2 / 0.59, 3.4 rows, 11 + 34.
    let wide = "SELECT * FROM o WHERE x > 40 ORDER BY v LIMIT 2";
    assert_eq!(read_of(&tx, wide, &chosen), ordered("o_v"));
    assert_eq!(
        explained(&tx, wide, &chosen),
        [
            "limit 2",
            "  sort v",
            "    search o",
            "      index o_v: all",
            "      ids: index order",
            "      filter: x > 40",
            "      gives up after: 14 rows, then:",
            "        index o_x: x > 40",
            "        ids: sorted",
            "      estimate: 4 rows read (guessed), 2 kept, cost 46",
            "output: id INTEGER = id, x INTEGER = x, v INTEGER = v",
        ]
    );
    // Not counted: the rule's read of `x > 40`, sorted.
    let never = Choices {
        counts: Some(Counts::Never),
        ..Choices::default()
    };
    assert_eq!(read_of(&tx, wide, &never), sorted("o_x"));
    // Given 100,000 rows, the 940 of `x > 5` sorted cost 100 + 9,400; in order, 8 rows of
    // the window over a share of 0.0094, 851 by id, cost 100 + 8,511, and 9, 957 by id,
    // 100 + 9,574, more than the sort, both within the budget of 10,000.
    let long = Choices {
        lengths: Some(vec![100_000]),
        counts: Some(Counts::Always),
        pick: Some(Pick::Chosen),
        ..Choices::default()
    };
    let limit = |n: u64| format!("SELECT * FROM o WHERE x > 5 ORDER BY v LIMIT {n}");
    assert_eq!(read_of(&tx, &limit(8), &long), ordered("o_v"));
    assert_eq!(read_of(&tx, &limit(9), &long), sorted("o_x"));
    // Eight ranges of `x`, 80 rows, sorted cost 88 + 800; in order, 2 rows over a share
    // of 0.08 are 25 by id, within the budget of 100, 11 + 250, but at four times those
    // rows, 100, 11 + 1,000, past the sort: the margin turns it away
    // (`docs/sql-heuristics-plan.md`, section 6; a plan its step 5 moved, which read `o_v`
    // in its order). Without the margin, as before; 8 rows, 100 by id, past the budget.
    let budget = |n: u64| {
        format!("SELECT * FROM o WHERE x IN (51, 52, 53, 54, 55, 56, 57, 58) ORDER BY v LIMIT {n}")
    };
    let unmargined = Choices {
        tuning: Some(Tuning {
            ordered: false,
            ..Tuning::ALL
        }),
        ..Choices::default()
    };
    assert_eq!(read_of(&tx, &budget(1), &chosen), ordered("o_v"));
    assert_eq!(read_of(&tx, &budget(2), &chosen), sorted("o_x"));
    assert_eq!(read_of(&tx, &budget(2), &unmargined), ordered("o_v"));
    for choices in [&chosen, &unmargined] {
        assert_eq!(read_of(&tx, &budget(8), choices), sorted("o_x"));
    }
    // 25 ranges of `x`, not counted: sorted 275 + 1,000 by the guess of 250 rows; `o_v`
    // read whole, past the budget (a window of 25 over a quarter, 100 by id), would scan
    // after about a scan's worth, 2,000, but a scan is never weighed against an index:
    // sorted.
    let values: Vec<String> = (51..76).map(|v| v.to_string()).collect();
    let past = format!(
        "SELECT * FROM o WHERE x IN ({}) ORDER BY v LIMIT 25",
        values.join(", ")
    );
    assert_eq!(read_of(&tx, &past, &chosen), sorted("o_x"));
    // `x = 5` fixes `x` of `o_xv`, which holds `v` under it: its 10 rows in order, 2 by id,
    // 11 + 20, over `o_x`'s 10 sorted, 11 + 100; by the rule, `o_x`.
    let fixed = "SELECT * FROM o WHERE x = 5 ORDER BY v LIMIT 2";
    assert_eq!(read_of(&tx, fixed, &chosen), ordered("o_xv"));
    assert_eq!(read_of(&tx, fixed, &never), sorted("o_x"));
    // It stops early, after the window over the share kept: 2 rows guessed, not the 10
    // its range was counted to hold (found by the second review). Within the margin: its
    // reads at four times its 2 rows, 8 by id, 11 + 80, cost no more than either read
    // sorted, 11 + 100; it gives up after 8 rows onto itself sorted, no read sorted being
    // cheaper (`docs/sql-heuristics-plan.md`, section 6).
    assert_eq!(
        explained(&tx, fixed, &chosen),
        [
            "limit 2",
            "  sort v",
            "    search o",
            "      index o_xv: x = 5",
            "      ids: index order",
            "      gives up after: 8 rows, then:",
            "        index o_xv: x = 5",
            "        ids: sorted",
            "      estimate: 2 rows read (guessed), 2 kept, cost 32",
            "output: id INTEGER = id, x INTEGER = x, v INTEGER = v",
        ]
    );
    // A window past its 10 rows reads all of them: counted. In order, a search of two
    // columns, 11 and 4 probes of 9 among the guessed 10 rows of a value of `x`
    // (`docs/sql-heuristics-plan.md`, section 5), and 100, behind `o_x`'s sort of the same
    // 10 with `v > 0` left to filter, a search of one column, 11 and 100: a plan its step 4
    // moved.
    let all = "SELECT * FROM o WHERE x = 5 AND v > 0 ORDER BY v LIMIT 12";
    assert_eq!(read_of(&tx, all, &chosen), sorted("o_x"));
    assert_eq!(
        explained(&tx, all, &chosen),
        [
            "limit 12",
            "  sort v",
            "    search o",
            "      index o_x: x = 5",
            "      ids: sorted",
            "      filter: v > 0",
            "      estimate: 10 rows read (counted), 3 kept, cost 112",
            "output: id INTEGER = id, x INTEGER = x, v INTEGER = v",
        ]
    );
    // A candidate that holds the order past the budget (a window of 25 is 100 by id):
    // `o_v`'s 990 rows of `v > 10`, read sorted from the start, a search and 1,000, against
    // 25 ranges of `x` sorted, 25 searches of one column at 11 and the length, 1,275
    // (`docs/sql-heuristics-plan.md`, section 6: a plan its steps 4 and 5 moved). Without
    // section 6, `order::access` read it in its order, about a scan's worth by id first, and
    // its estimate paid the waste (found by the counts plan's second review), 2,011: `x`'s.
    let wasted = format!(
        "SELECT * FROM o WHERE x IN ({}) AND v > 10 ORDER BY v LIMIT 25",
        values.join(", ")
    );
    assert_eq!(read_of(&tx, &wasted, &chosen), sorted("o_v"));
    let lines = explained(&tx, &wasted, &chosen);
    assert_eq!(
        lines[6],
        "      estimate: 990 rows read (counted), 25 kept, cost 1110"
    );
    assert_eq!(read_of(&tx, &wasted, &unmargined), sorted("o_x"));
    // No `WHERE` index: the index of the order read whole, as before, counted or not.
    let none = "SELECT * FROM o ORDER BY v LIMIT 2";
    assert_eq!(read_of(&tx, none, &chosen), ordered("o_v"));
    assert_eq!(read_of(&tx, none, &never), ordered("o_v"));
}
