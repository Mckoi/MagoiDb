//! The ordered read's margin, budget and fallback (`docs/sql-heuristics-plan.md`, section
//! 6), on `c` of 1,000 rows, counted, its `z = 1` on the last 600 by id, `w` the id: the
//! read in `w`'s order taken within the margin and turned away past it; a holding candidate
//! the margin turns away, and the only one, read sorted from the start; the budget the
//! lesser of its two; the fallback the cheapest read sorted, the ordered candidate itself
//! where no other is cheaper; the far end's rows read by `note::take`, with the section and
//! without it; the rule's ordered read, no weighing, as before; factors 0 and `u64::MAX`
//! with a fallback; a fallback whose filter holds a subquery, finished, costed and written;
//! an `UPDATE` and a `DELETE` with keys and a `LIMIT`; and the text whole. The costs are
//! worked out from the prices: a search of an INTEGER key 11 at 1,000 rows, a row by id 64.

use super::support::{Sim, check_text, plan_with, query, run, setup_tables};
use crate::model::tables::{Tx, Value};
use crate::sql::exec::{self, Factor, note};
use crate::sql::plan::{Access, Choices, Ids, Node, Tuning};

/// `c`: 1,000 rows, `id` 1 to 1,000, `z` 1 past 400 and else `id % 9 + 2`, `w` the id, `t`
/// a TEXT of `id % 7`; an index on `z` and one on `w`. `p`, the same rows, one index on
/// `(z, w)`. `d`: `k` 1 to 1,000, an index on it.
fn tables(name: &str) -> (impl Sized, impl Sized, Tx<Sim>) {
    let (c, engine, db) = setup_tables(name);
    let mut tx = db.begin().unwrap();
    let rows: Vec<String> = (1..=1_000)
        .map(|i| {
            let z = if i > 400 { 1 } else { i % 9 + 2 };
            format!("({i}, {z}, {i}, 't{}')", i % 7)
        })
        .collect();
    for text in [
        "CREATE TABLE c (id INTEGER PRIMARY KEY, z INTEGER, w INTEGER, t TEXT)".to_string(),
        "CREATE INDEX c_z ON c (z)".to_string(),
        "CREATE INDEX c_w ON c (w)".to_string(),
        format!("INSERT INTO c VALUES {}", rows.join(", ")),
        "CREATE TABLE p (id INTEGER PRIMARY KEY, z INTEGER, w INTEGER, t TEXT)".to_string(),
        "CREATE INDEX p_zw ON p (z, w)".to_string(),
        "INSERT INTO p SELECT * FROM c".to_string(),
        "CREATE TABLE s (id INTEGER PRIMARY KEY, z INTEGER, w INTEGER, x INTEGER, t TEXT)"
            .to_string(),
        "CREATE INDEX s_zw ON s (z, w)".to_string(),
        "CREATE INDEX s_x ON s (x)".to_string(),
        "CREATE INDEX s_tw ON s (t, w)".to_string(),
        "INSERT INTO s SELECT id, z, w, mod(id, 13), 'a' FROM c WHERE id > 400".to_string(),
        "INSERT INTO s SELECT id, z, w, mod(id, 13), 'b' FROM c WHERE id <= 400".to_string(),
        "CREATE TABLE d (k INTEGER)".to_string(),
        "CREATE INDEX d_k ON d (k)".to_string(),
        "INSERT INTO d SELECT id FROM c".to_string(),
    ] {
        run(&mut tx, &text).unwrap();
    }
    (c, engine, tx)
}

/// Section 6 off, every other section on.
fn unmargined() -> Choices {
    Choices {
        tuning: Some(Tuning {
            ordered: false,
            ..Tuning::ALL
        }),
        ..Choices::default()
    }
}

/// The index `text`'s plan reads under `choices`, its ids, and its fallback's index and
/// budget, where it has one.
fn read_of(tx: &Tx<Sim>, text: &str, choices: &Choices) -> (String, Ids, Option<(String, u64)>) {
    let plan = plan_with(tx, text, choices);
    check_text(&plan);
    let access = match &plan.0 {
        Node::Query { access, .. } | Node::Update { access, .. } | Node::Delete { access, .. } => {
            access
        }
        other => panic!("{text}: {other:?}"),
    };
    match access {
        Access::Index {
            index, ids, then, ..
        } => (
            index.clone(),
            *ids,
            then.as_ref().map(|t| (t.index.clone(), t.budget)),
        ),
        Access::Scan => ("scan".to_string(), Ids::Any, None),
        Access::Made { index, ids, .. } => (index.clone(), *ids, None),
        Access::Merged(_) => ("merged".to_string(), Ids::Sorted, None),
        Access::Skipped(_) => ("skipped".to_string(), Ids::Sorted, None),
    }
}

/// The rows of `text` planned by `choices` and run at `factor`, and the rows read by id and
/// walked.
fn rows_read(
    tx: &mut Tx<Sim>,
    text: &str,
    choices: &Choices,
    factor: Factor,
) -> (Vec<Vec<Value>>, (u64, u64)) {
    let plan = plan_with(tx, text, choices);
    note::take();
    let rows = exec::run_with(tx, plan, factor).unwrap().rows().to_vec();
    (rows, note::take())
}

fn ids(rows: &[Vec<Value>]) -> Vec<i64> {
    rows.iter()
        .map(|r| match r[0] {
            Value::Integer(i) => i,
            ref other => panic!("{other:?}"),
        })
        .collect()
}

/// The far end: `z = 1` keeps 600 of 1,000 rows, so `c_w` read whole in its order is
/// expected to read 2 / 0.6, 3.3 rows by id, 11 + 213, within the budget of 15.6 and, at
/// four times those rows, 13.3, 11 + 853, within the margin of `c_z` sorted, 11 + 1,000:
/// taken, giving up after 14 rows onto `c_z` sorted. Its kept rows lie past 400, so it
/// gives up: 14 rows by id, then `c_z`'s 600 ids walked; before the section, 15 by id
/// (`n / 64`) and then the scan, 1,000 walked. At 0 it never gives up (402 by id); at
/// `u64::MAX` it goes straight to the fallback. The rows are the same each way.
#[test]
fn the_far_end_gives_up_onto_the_cheapest_read_sorted() {
    let (_c, _magoi, mut tx) = tables("sql_ordered_far");
    let text = "SELECT id FROM c WHERE z = 1 ORDER BY w LIMIT 2";
    let chosen = Choices::default();
    assert_eq!(
        read_of(&tx, text, &chosen),
        (
            "c_w".to_string(),
            Ids::InIndexOrder,
            Some(("c_z".to_string(), 14))
        )
    );
    let plan = plan_with(&tx, &format!("EXPLAIN {text}"), &chosen);
    assert_eq!(
        plan.to_string().lines().collect::<Vec<_>>(),
        [
            "limit 2",
            "  sort w",
            "    search c",
            "      index c_w: all",
            "      ids: index order",
            "      columns: id, z, w",
            "      filter: z = 1",
            "      gives up after: 14 rows, then:",
            "        index c_z: z = 1",
            "        ids: sorted",
            "output: id INTEGER = id",
        ]
    );
    let want = vec![vec![Value::Integer(401)], vec![Value::Integer(402)]];
    let cases = [
        (&chosen, Factor::Measured, (14, 600)),
        (&chosen, Factor::Fixed(0), (402, 0)),
        (&chosen, Factor::Fixed(u64::MAX), (0, 600)),
    ];
    for (choices, factor, read) in cases {
        let (rows, got) = rows_read(&mut tx, text, choices, factor);
        assert_eq!((rows, got), (want.clone(), read), "{factor:?}");
    }
    // Without the section: the same read in its order, no fallback, the scan after it.
    let off = unmargined();
    assert_eq!(
        read_of(&tx, text, &off),
        ("c_w".to_string(), Ids::InIndexOrder, None)
    );
    for (factor, read) in [
        (Factor::Measured, (15, 1_000)),
        (Factor::Fixed(u64::MAX), (0, 1_000)),
    ] {
        let (rows, got) = rows_read(&mut tx, text, &off, factor);
        assert_eq!((rows, got), (want.clone(), read), "{factor:?}");
    }
    // The one-row budget of the tests: one row by id, then the fallback, at 0 by id.
    let was = exec::order::budget::set(true);
    let (rows, got) = rows_read(&mut tx, text, &chosen, Factor::Fixed(0));
    exec::order::budget::set(was);
    assert_eq!((rows, got), (want, (601, 0)));
}

/// The margin either side: `LIMIT 3` is expected to read 5 rows, within the budget (320
/// by id), 11 + 320, less than `c_z` sorted, but at four times those rows 11 + 1,280, past
/// it: sorted, which the rule without the margin read in its order. On `p`, one candidate,
/// `p_zw`, holds `w` under `z = 1`: `LIMIT 3` reads 3 of its 600 rows in its order, 12 at
/// four times, 11 + 768, within its own read sorted, 11 + 1,000, and falls back onto itself;
/// `LIMIT 5`, 11 + 1,280, is turned away and read sorted, though it holds the order. Each
/// slot read is priced (`docs/sql-new-reads-plan.md`, section 2): the read sorted pays its
/// 600, 60, so `LIMIT 4`, 11 + 1,024 and 16 slots, is within it since step 1 of that plan.
#[test]
fn the_margin() {
    let (_c, _magoi, mut tx) = tables("sql_ordered_margin");
    let chosen = Choices::default();
    let text = "SELECT id FROM c WHERE z = 1 ORDER BY w LIMIT 3";
    assert_eq!(
        read_of(&tx, text, &chosen),
        ("c_z".to_string(), Ids::Sorted, None)
    );
    assert_eq!(
        read_of(&tx, text, &unmargined()),
        ("c_w".to_string(), Ids::InIndexOrder, None)
    );
    let within = "SELECT id FROM p WHERE z = 1 ORDER BY w LIMIT 3";
    assert_eq!(
        read_of(&tx, within, &chosen),
        (
            "p_zw".to_string(),
            Ids::InIndexOrder,
            Some(("p_zw".to_string(), 12))
        )
    );
    let four = "SELECT id FROM p WHERE z = 1 ORDER BY w LIMIT 4";
    assert_eq!(
        read_of(&tx, four, &chosen),
        (
            "p_zw".to_string(),
            Ids::InIndexOrder,
            Some(("p_zw".to_string(), 16))
        )
    );
    let past = "SELECT id FROM p WHERE z = 1 ORDER BY w LIMIT 5";
    assert_eq!(
        read_of(&tx, past, &chosen),
        ("p_zw".to_string(), Ids::Sorted, None)
    );
    assert_eq!(
        read_of(&tx, past, &unmargined()),
        ("p_zw".to_string(), Ids::InIndexOrder, None)
    );
    // Its rows each way, at three factors.
    for text in [text, within, past] {
        let want = query(&mut tx, &text.replace(" LIMIT", ", id LIMIT"));
        for choices in [chosen.clone(), unmargined()] {
            for factor in [Factor::Fixed(0), Factor::Measured, Factor::Fixed(u64::MAX)] {
                let (rows, _) = rows_read(&mut tx, text, &choices, factor);
                assert_eq!(rows, want, "{text} {factor:?}");
            }
        }
    }
}

/// A filter that runs a correlated subquery for each row it tests: `c_z` sorted runs it for
/// each of its 600 rows, `c_w` in its order for each row it reads, so the margin takes the
/// ordered read where rows by id alone would not (`LIMIT 3`, the subquery's conjunct
/// guessed to keep 3 rows in 10: 10 rows expected, 40 at four times, 11 + 2,560 and their
/// runs, against 1,011 and 600 runs). Its budget is the lesser of its two: four times 10 is
/// 40, past `n / 64`, 15.6, so it gives up after 15 rows by id. The fallback's filter holds
/// the subquery: finished, costed and written, and read at `u64::MAX`.
#[test]
fn a_filters_runs_and_the_lesser_budget() {
    let (_c, _magoi, mut tx) = tables("sql_ordered_runs");
    let chosen = Choices::default();
    let text = "SELECT id FROM c WHERE z = 1 AND (SELECT count(*) FROM d WHERE d.k = c.id) > 0 \
                ORDER BY w LIMIT 3";
    assert_eq!(
        read_of(&tx, text, &chosen),
        (
            "c_w".to_string(),
            Ids::InIndexOrder,
            Some(("c_z".to_string(), 40))
        )
    );
    let plan = plan_with(&tx, &format!("EXPLAIN {text}"), &chosen);
    let lines: Vec<String> = plan.to_string().lines().map(str::to_string).collect();
    let at = (lines.iter())
        .position(|l| l.trim() == "gives up after: 40 rows, then:")
        .expect("a fallback");
    assert_eq!(lines[at + 1].trim(), "index c_z: z = 1");
    assert_eq!(lines[at + 2].trim(), "ids: sorted");
    assert_eq!(
        lines[at + 3].trim(),
        "filter: (subquery 0) > 0",
        "{lines:#?}"
    );
    let want = vec![
        vec![Value::Integer(401)],
        vec![Value::Integer(402)],
        vec![Value::Integer(403)],
    ];
    // Rows by id: at the length's factor 15 of `c`, then the fallback's 600 walked, each
    // running the subquery, an entry of `d`'s index read alone (`docs/sql-new-reads-plan.md`,
    // section 14), no row; at 0, 403 of `c` and the 3 runs of the rows with `z = 1`; at
    // `u64::MAX` none of `c`, and the fallback's 600 runs.
    for (factor, by_id, entries) in [
        (Factor::Measured, 15, 600),
        (Factor::Fixed(0), 403, 3),
        (Factor::Fixed(u64::MAX), 0, 600),
    ] {
        note::entries();
        let (rows, (got, _)) = rows_read(&mut tx, text, &chosen, factor);
        let alone = note::entries();
        assert_eq!(
            (rows, got, alone),
            (want.clone(), by_id, entries),
            "{factor:?}"
        );
    }
    // `EXPLAIN ESTIMATE` costs the read in order, its runs among it.
    let estimated = plan_with(&tx, &format!("EXPLAIN ESTIMATE {text}"), &chosen);
    check_text(&estimated);
}

/// No weighing, the rule's: a table read by no `WHERE` index takes `w`'s index for the
/// order, read whole in its order with no fallback; and the reads a test forces
/// (`Pick::Nth`) are read as before.
#[test]
fn the_rules_ordered_read_as_before() {
    let (_c, _magoi, tx) = tables("sql_ordered_rule");
    let chosen = Choices::default();
    assert_eq!(
        read_of(&tx, "SELECT id FROM c ORDER BY w LIMIT 2", &chosen),
        ("c_w".to_string(), Ids::InIndexOrder, None)
    );
    let nth = Choices {
        pick: Some(crate::sql::plan::Pick::Nth(1)),
        ..Choices::default()
    };
    assert_eq!(
        read_of(&tx, "SELECT id FROM c WHERE z = 1 ORDER BY w LIMIT 2", &nth),
        ("c_w".to_string(), Ids::InIndexOrder, None)
    );
}

/// The fallback's filter and the margin's searches, on `s`, given 100,000 rows and its
/// statistics (2 values of `z` and of `t`, 13 of `x`), its ranges counted: `x = 0`, 76 rows,
/// read sorted costs 75 + 76 by id, 4,939, the cheapest; `s_zw` read in its order under `z =
/// 1` is expected to read 15.8 rows, 75 + 1,011, its margin at four times them 75 + 4,042,
/// within it: taken, giving up after 64 rows onto `s_x`, whose filter is `z = 1`, what `s_zw`'s ranges
/// answered (the ordered read's filter, `x = 0`, would give the row of least `w` of `x = 0`
/// whatever its `z`: 13, where the answer is 403). Under `t = 'a'` in its place, `s_tw`'s
/// key is TEXT, its search 75 and 17 probes of 115, 2,030: the read in order, 2,030 + 1,011,
/// still costs least, but its margin, 2,030 + 4,042, passes the cheapest read sorted, which
/// rows by id alone (4,042) would not: sorted.
#[test]
fn the_fallbacks_filter_and_the_margins_searches() {
    use crate::model::tables::Statistics;
    use crate::sql::plan::{Analysed, Counts, Pick};
    let (_c, _magoi, mut tx) = tables("sql_ordered_longer");
    let given = Choices {
        lengths: Some(vec![100_000]),
        counts: Some(Counts::Always),
        pick: Some(Pick::Chosen),
        tuning: Some(Tuning::ALL),
        statistics: Some(Analysed::Given(vec![Some(Statistics::given(
            100_000,
            &[
                ("s_pkey", &[100_000]),
                ("s_zw", &[2, 100_000]),
                ("s_x", &[13]),
                ("s_tw", &[2, 100_000]),
            ],
        ))])),
        ..Choices::default()
    };
    let text = "SELECT id FROM s WHERE z = 1 AND x = 0 ORDER BY w LIMIT 1";
    assert_eq!(
        read_of(&tx, text, &given),
        (
            "s_zw".to_string(),
            Ids::InIndexOrder,
            Some(("s_x".to_string(), 64))
        )
    );
    let plan = plan_with(&tx, &format!("EXPLAIN {text}"), &given);
    let lines: Vec<String> = plan.to_string().lines().map(str::to_string).collect();
    let at = (lines.iter())
        .position(|l| l.trim().starts_with("gives up after"))
        .expect("a fallback");
    assert_eq!(lines[at + 1].trim(), "index s_x: x = 0", "{lines:#?}");
    assert_eq!(lines[at + 3].trim(), "filter: z = 1", "{lines:#?}");
    for factor in [Factor::Fixed(0), Factor::Fixed(u64::MAX)] {
        let plan = plan_with(&tx, text, &given);
        let rows = exec::run_with(&mut tx, plan, factor)
            .unwrap()
            .rows()
            .to_vec();
        assert_eq!(ids(&rows), [403], "{factor:?}");
    }
    let text = "SELECT id FROM s WHERE t = 'a' AND x = 0 ORDER BY w LIMIT 1";
    assert_eq!(
        read_of(&tx, text, &given),
        ("s_x".to_string(), Ids::Sorted, None)
    );
    let plan = plan_with(&tx, text, &given);
    let rows = exec::run_with(&mut tx, plan, Factor::Measured)
        .unwrap()
        .rows()
        .to_vec();
    assert_eq!(ids(&rows), [403]);
}

/// An `UPDATE` and a `DELETE` with keys and a `LIMIT` read through the same path: a
/// fallback, given up onto, and the rows written those of the window.
#[test]
fn writes_with_keys_and_a_limit() {
    let (_c, _magoi, mut tx) = tables("sql_ordered_writes");
    let chosen = Choices::default();
    let update = "UPDATE c SET t = 'u' WHERE z = 1 ORDER BY w LIMIT 2";
    let delete = "DELETE FROM c WHERE z = 1 ORDER BY w DESC LIMIT 2";
    assert_eq!(
        read_of(&tx, update, &chosen).2,
        Some(("c_z".to_string(), 14))
    );
    assert_eq!(read_of(&tx, delete, &chosen).1, Ids::InReverseOrder);
    let plan = plan_with(&tx, update, &chosen);
    exec::run_with(&mut tx, plan, Factor::Measured).unwrap();
    assert_eq!(
        ids(&query(
            &mut tx,
            "SELECT id FROM c WHERE t = 'u' ORDER BY id"
        )),
        [401, 402]
    );
    let plan = plan_with(&tx, delete, &chosen);
    exec::run_with(&mut tx, plan, Factor::Fixed(u64::MAX)).unwrap();
    assert_eq!(
        ids(&query(
            &mut tx,
            "SELECT id FROM c WHERE id > 997 ORDER BY id"
        )),
        [998]
    );
}
