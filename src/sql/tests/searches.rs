//! A search priced by what it reads, a count's price, and what is counted
//! (`docs/sql-heuristics-plan.md`, section 5, build step 4, at its gate 1's numbers): a
//! search's and a count's price by hand for each row of section 5's table, a count open at
//! one end; which candidates are counted, either side of `COUNT_TIMES`, by `note::counts`,
//! for an INTEGER index and a TEXT one, and gate 1's check (`ta` counted from 100 rows,
//! `tb` left at 1,000 and counted at 3,000); a table with a candidate uncounted by its price
//! alone picked by the rule; candidates past `COUNTED_RANGES` on a short table and a
//! longer one; a lookup through a TEXT index weighed against holding, either side; a
//! made read planned reading no length, its set's search priced in its template; and,
//! after the review of steps 1 to 4: a value's rows no more than the table's, two unique
//! whole keys by the length and under `Counts::Never` (a plan and its `EXPLAIN ESTIMATE`
//! alike), the key's columns of a bound, a row bound, a row `BETWEEN`, a set and a row
//! set, and an analysed table by cost only where every candidate has a number of its own.

use super::support::{Sim, plan_with, run, setup_tables};
use crate::model::tables::{SearchReads, Tx};
use crate::sql::exec::note;
use crate::sql::plan::choose::{self, PROBE, SEARCH, SEARCH_BY_LENGTH};
use crate::sql::plan::numbers::COUNT_TIMES;
use crate::sql::plan::{Access, Choices, LoopOrder, Node, Tuning};

/// `ta<m>` (`p` of 10 values, `q` of 1,000, an index on each), `tb<m>` (as `ta`, and `s`
/// TEXT, an index on `p`, on `s`, without prefixes as `CREATE INDEX` makes it, and on `(p,
/// q)`), at 30, 100, 1,000 and 3,000 rows; `ten` and `wide` (`x` and `v`, each `id % 10`,
/// an index on each) of 10 and 1,000 rows; `o<n>` (`s` as `tb1000`'s first `n`) of 1, 2
/// and 10 rows; `u<n>` (`a` and `b`, a unique index on `a` and one on `(a, b)`) of 0 and
/// 100 rows.
fn tables(name: &str) -> (impl Sized, impl Sized, Tx<Sim>) {
    let (c, engine, db) = setup_tables(name);
    let mut tx = db.begin().unwrap();
    let letters = |i: u64| format!("s{:08}", i.wrapping_mul(2_654_435_761) % 100_000_000);
    let insert = |tx: &mut Tx<Sim>, table: &str, rows: Vec<String>| {
        for chunk in rows.chunks(500) {
            run(
                tx,
                &format!("INSERT INTO {table} VALUES {}", chunk.join(", ")),
            )
            .unwrap();
        }
    };
    for m in [30u64, 100, 1_000, 3_000] {
        for text in [
            format!("CREATE TABLE ta{m} (id INTEGER PRIMARY KEY, p INTEGER, q INTEGER)"),
            format!("CREATE INDEX ta{m}_p ON ta{m} (p)"),
            format!("CREATE INDEX ta{m}_q ON ta{m} (q)"),
            format!("CREATE TABLE tb{m} (id INTEGER PRIMARY KEY, p INTEGER, q INTEGER, s TEXT)"),
            format!("CREATE INDEX tb{m}_p ON tb{m} (p)"),
            format!("CREATE INDEX tb{m}_s ON tb{m} (s)"),
            format!("CREATE INDEX tb{m}_pq ON tb{m} (p, q)"),
        ] {
            run(&mut tx, &text).unwrap();
        }
        let ta = (1..=m)
            .map(|i| format!("({i}, {}, {})", i % 10, i % 1_000))
            .collect();
        insert(&mut tx, &format!("ta{m}"), ta);
        let tb = (1..=m)
            .map(|i| format!("({i}, {}, {}, '{}')", i % 10, i % 1_000, letters(i)))
            .collect();
        insert(&mut tx, &format!("tb{m}"), tb);
    }
    for (name, m) in [("ten", 10u64), ("wide", 1_000)] {
        for text in [
            format!("CREATE TABLE {name} (id INTEGER PRIMARY KEY, x INTEGER, v INTEGER)"),
            format!("CREATE INDEX {name}_x ON {name} (x)"),
            format!("CREATE INDEX {name}_v ON {name} (v)"),
        ] {
            run(&mut tx, &text).unwrap();
        }
        let rows = (1..=m)
            .map(|i| format!("({i}, {}, {})", i % 10, i % 10))
            .collect();
        insert(&mut tx, name, rows);
    }
    for n in [1u64, 2, 10] {
        run(
            &mut tx,
            &format!("CREATE TABLE o{n} (id INTEGER PRIMARY KEY, s TEXT)"),
        )
        .unwrap();
        let rows = (1..=n)
            .map(|i| format!("({i}, '{}')", letters(i)))
            .collect();
        insert(&mut tx, &format!("o{n}"), rows);
    }
    for n in [0u64, 100] {
        for text in [
            format!("CREATE TABLE u{n} (a INTEGER, b INTEGER)"),
            format!("CREATE UNIQUE INDEX u{n}_a ON u{n} (a)"),
            format!("CREATE UNIQUE INDEX u{n}_ab ON u{n} (a, b)"),
        ] {
            run(&mut tx, &text).unwrap();
        }
        let rows = (1..=n).map(|i| format!("({i}, {i})")).collect();
        insert(&mut tx, &format!("u{n}"), rows);
    }
    (c, engine, tx)
}

/// The ranges counted, and the index read, when `text` is planned under `choices`.
fn counted(tx: &Tx<Sim>, text: &str, choices: &Choices) -> (u64, String) {
    note::counts();
    let plan = plan_with(tx, text, choices);
    let counts = note::counts();
    let index = match plan.0 {
        Node::Query {
            access: Access::Index { index, .. } | Access::Made { index, .. },
            ..
        } => index,
        Node::Query { .. } => "scan".to_string(),
        other => panic!("{text}: {other:?}"),
    };
    (counts, index)
}

/// Section 5's table by hand: a search its prefix settles 11 at 1,000 rows; one among the
/// rows of one value (the guess, 10: 4 probes) and one at every step (10 probes) each 9 a
/// probe more; a count of a point 0.8 of the search and one search's probes, of a range of
/// two bounded ends two searches' probes, of one open at one end one's; and `SEARCH` where
/// the section is off.
#[test]
fn a_search_and_a_count_by_hand() {
    // The prices at every length measured.
    for (n, search, probe) in [
        (1_000.0, 11.0, 9.0),
        (3_000.0, 17.0, 11.0),
        (10_000.0, 24.0, 12.0),
        (30_000.0, 38.0, 13.0),
        (100_000.0, 75.0, 19.0),
        (300_000.0, 130.0, 40.0),
        (1_000_000.0, 130.0, 200.0),
        (3_000_000.0, 750.0, 300.0),
    ] {
        let at = (SEARCH_BY_LENGTH.at(n), PROBE.at(n));
        assert_eq!(at, (search, probe), "{n}");
    }
    let n = 1_000.0;
    assert_eq!((SEARCH_BY_LENGTH.at(n), PROBE.at(n)), (11.0, 9.0));
    let none = Some((SearchReads::None, 10.0));
    let among = Some((SearchReads::AmongOneValue, 10.0));
    let every = Some((SearchReads::Every, 10.0));
    assert_eq!(choose::search(Tuning::ALL, none, n), 11.0);
    assert_eq!(choose::search(Tuning::ALL, among, n), 11.0 + 4.0 * 9.0);
    assert_eq!(choose::search(Tuning::ALL, every, n), 11.0 + 10.0 * 9.0);
    assert_eq!(choose::search(Tuning::ALL, None, n), 11.0);
    // The rows a value analysed: 1,000 of them, 10 probes.
    let analysed = Some((SearchReads::AmongOneValue, 1_000.0));
    assert_eq!(choose::search(Tuning::ALL, analysed, n), 11.0 + 10.0 * 9.0);
    for searched in [none, among, every, None] {
        assert_eq!(choose::search(Tuning::NONE, searched, n), SEARCH);
    }
    let point = 0.8 * 11.0;
    assert_eq!(choose::count(none, n, 1.0, 1.0), point);
    assert_eq!(choose::count(every, n, 1.0, 1.0), point + 10.0 * 9.0);
    assert_eq!(choose::count(every, n, 1.0, 2.0), point + 20.0 * 9.0);
    // Open at one end, and a range open at both, which searches nothing.
    assert_eq!(choose::count(every, n, 1.0, 1.0), point + 10.0 * 9.0);
    assert_eq!(choose::count(every, n, 1.0, 0.0), point);
    // Two points: twice.
    assert_eq!(choose::count(among, n, 2.0, 2.0), 2.0 * point + 8.0 * 9.0);
    assert_eq!(COUNT_TIMES, 4.0);
    // A value's rows no more than the table's: a search among them never takes more
    // probes than one at every step, the guess on a table shorter than it (4 rows: 2
    // probes, not 4) and statistics of a table that shrank alike.
    for length in [0.0, 1.0, 2.0, 4.0, 9.0, 10.0, 100.0, 1_000.0, 3_000_000.0] {
        for rows_a_value in [1.0, 10.0, 1_000.0, 1e7] {
            let among = (SearchReads::AmongOneValue, rows_a_value);
            let every = (SearchReads::Every, rows_a_value);
            assert!(
                choose::probes(among, length) <= choose::probes(every, length),
                "{length} rows, {rows_a_value} a value"
            );
        }
    }
    assert_eq!(choose::probes((SearchReads::AmongOneValue, 10.0), 4.0), 2.0);
    assert_eq!(choose::probes((SearchReads::AmongOneValue, 10.0), 0.0), 0.0);
}

/// Two unique whole keys, `u<n>_a` (a search of one INTEGER column) and `u<n>_ab` (of two,
/// among one value's rows), each a number of its own, so that the table is picked by cost:
/// on the empty `u0` each search costs 11, no probe, and the first of equal costs is the
/// rule's, `u0_ab`; on `u100` `u100_ab`'s takes 4 probes (the guess of 10 rows a value),
/// and `u100_a` is picked. Under `Counts::Never`, nothing counted and no statistics, the
/// rule's `u100_ab`, the plan and its `EXPLAIN ESTIMATE` alike.
#[test]
fn unique_keys_by_the_length() {
    let (_c, _magoi, tx) = tables("sql_searches_unique");
    let chosen = Choices::default();
    let text = |n: u64| format!("SELECT * FROM u{n} WHERE a = 1 AND b = 2");
    assert_eq!(counted(&tx, &text(0), &chosen), (0, "u0_ab".to_string()));
    assert_eq!(counted(&tx, &text(100), &chosen), (0, "u100_a".to_string()));
    let estimated = format!("EXPLAIN ESTIMATE {}", text(100));
    assert_eq!(counted(&tx, &estimated, &chosen), (0, "u100_a".to_string()));
    let never = Choices {
        counts: Some(crate::sql::plan::Counts::Never),
        ..Choices::default()
    };
    assert_eq!(counted(&tx, &text(100), &never), (0, "u100_ab".to_string()));
    assert_eq!(counted(&tx, &estimated, &never), (0, "u100_ab".to_string()));
}

/// Which candidates are counted (`COUNT_TIMES` times a count's price within the table's
/// length), and gate 1's check: `ta`'s two INTEGER candidates counted from 100 rows (four
/// times 8.8 is 35) but not at 30, its pick then `q`'s by cost; `tb`'s count of `s` (a TEXT
/// index without prefixes, 8.8 and 7 probes of 9, 72) not within 100 rows four times,
/// so that the table is picked by the rule and nothing counted (the rule's candidate's
/// count would weigh nothing), but under `EXPLAIN ESTIMATE`, whose estimate takes the
/// rule's candidate's count; and within 1,000 (8.8 and 10 probes of 9, 99) and 3,000, every
/// candidate counted and `s` picked by cost.
#[test]
fn which_candidates_are_counted_by_price() {
    let (_c, _magoi, tx) = tables("sql_searches_counted");
    // A read of one index, as section 5 weighs them: `p = 3 AND q = 7` met through both
    // (`docs/sql-new-reads-plan.md`, section 11) off.
    let chosen = Choices {
        new_reads: Some(crate::sql::plan::NewReads {
            merged: false,
            ..crate::sql::plan::NewReads::ALL
        }),
        ..Choices::default()
    };
    let ta = |m: u64| format!("SELECT id FROM ta{m} WHERE p = 3 AND q = 7");
    assert_eq!(counted(&tx, &ta(30), &chosen), (0, "ta30_p".to_string()));
    assert_eq!(counted(&tx, &ta(100), &chosen), (2, "ta100_q".to_string()));
    assert_eq!(
        counted(&tx, &ta(1_000), &chosen),
        (2, "ta1000_q".to_string())
    );
    let tb = |m: u64| format!("SELECT id FROM tb{m} WHERE p = 3 AND s = 's00000001'");
    assert_eq!(counted(&tx, &tb(100), &chosen), (0, "tb100_p".to_string()));
    assert_eq!(
        counted(&tx, &tb(1_000), &chosen),
        (3, "tb1000_s".to_string())
    );
    let estimated = format!("EXPLAIN ESTIMATE {}", tb(100));
    assert_eq!(
        counted(&tx, &estimated, &chosen),
        (1, "tb100_p".to_string())
    );
    assert_eq!(
        counted(&tx, &tb(3_000), &chosen),
        (3, "tb3000_s".to_string())
    );
    // The section off: the counts plan's rule, nothing counted below `COUNTED_ROWS`, and
    // every candidate at or past it.
    let off = Choices {
        tuning: Some(Tuning::NONE),
        ..Choices::default()
    };
    assert_eq!(counted(&tx, &ta(100), &off), (0, "ta100_p".to_string()));
    assert_eq!(counted(&tx, &tb(1_000), &off), (3, "tb1000_s".to_string()));
}

/// A candidate past `COUNTED_RANGES` (`x IN` 11 values) beside one counted (`v = 3`): on
/// `wide` (1,000 rows) its guess is a number of its own, one of its ranges' counts being
/// within the length four times, so the table is picked by cost, `v`'s 100 rows against
/// the guessed 110 of `x`; on `ten` (10 rows) four times a count of 8.8 is past the length,
/// nothing is counted, and the rule picks `x`, the first of the two.
#[test]
fn candidates_past_counted_ranges() {
    let (_c, _magoi, tx) = tables("sql_searches_ranges");
    let text = |t: &str| {
        format!("SELECT id FROM {t} WHERE x IN (0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10) AND v = 3")
    };
    let chosen = Choices::default();
    assert_eq!(
        counted(&tx, &text("wide"), &chosen),
        (1, "wide_v".to_string())
    );
    assert_eq!(
        counted(&tx, &text("ten"), &chosen),
        (0, "ten_x".to_string())
    );
}

/// A lookup through a TEXT index without prefixes, for one outer row: it costs a search of
/// every step, 11 and 8 probes of 9 at 130 rows and 7 at 100, and its 10 rows (guessed), 10
/// each: 183 and 174. Holding the table costs its read, 0.3 for each of its rows tried and
/// `HOLD`, 0.25, for each held. So 130 rows are looked up (183 against 202) and 100 held (174
/// against 155), which a search its prefix settles, 111, would look up; with the sections off
/// a lookup costs 200, nothing is paid to hold, and both are held.
#[test]
fn a_lookup_through_a_text_index_against_holding() {
    let (_c, _magoi, tx) = tables("sql_searches_lookup");
    let read_of = |length: u64, tuning: Tuning| {
        let text = "SELECT o1.id, tb1000.id FROM o1 JOIN tb1000 ON tb1000.s = o1.s";
        let choices = Choices {
            order: LoopOrder::Given(vec![0, 1]),
            lengths: Some(vec![1, length]),
            tuning: Some(tuning),
            ..Choices::default()
        };
        let plan = plan_with(&tx, &format!("EXPLAIN {text}"), &choices).to_string();
        let step = (plan.lines().map(str::trim))
            .find(|l| l.starts_with("lookup tb1000") || l.starts_with("hold tb1000"))
            .unwrap_or_else(|| panic!("{plan}"))
            .to_string();
        step.split(' ').next().unwrap().to_string()
    };
    assert_eq!(read_of(130, Tuning::ALL), "lookup");
    assert_eq!(read_of(100, Tuning::ALL), "hold");
    assert_eq!(read_of(130, Tuning::NONE), "hold");
    assert_eq!(read_of(100, Tuning::NONE), "hold");
}

/// A made read of one table is planned reading no length of its table (one length read,
/// the subquery's, whose block is estimated as every subquery's is), and its set's
/// template says what a search of its index reads, the rows a value the guess: the read
/// works the price out from the length it reads when it opens.
#[test]
fn a_made_read_is_priced_reading_no_length() {
    let (_c, _magoi, tx) = tables("sql_searches_made");
    let text = "SELECT id FROM tb1000 WHERE s IN (SELECT s FROM o2)";
    note::lengths();
    let plan = plan_with(&tx, text, &Choices::default());
    assert_eq!(note::lengths(), 1);
    let Node::Query {
        access: Access::Made { index, values, .. },
        ..
    } = plan.0
    else {
        panic!("{text}");
    };
    assert_eq!(index, "tb1000_s");
    assert_eq!(values[0].search, Some((SearchReads::Every, 10.0)));
    let off = Choices {
        tuning: Some(Tuning::NONE),
        ..Choices::default()
    };
    let Node::Query {
        access: Access::Made { values, .. },
        ..
    } = plan_with(&tx, text, &off).0
    else {
        panic!("{text}");
    };
    assert_eq!(values[0].search, None);
    // Read as ranges where its 2 points cost less than the table, 2 times 291 within 1,000
    // rows: their 2 rows, ids 1 and 2 side by side and so walked (section 3), and `o2`'s 2
    // by the subquery's scan; not a scan of `tb1000`.
    let mut tx = tx;
    note::take();
    let rows = super::support::query(&mut tx, text);
    assert_eq!(rows.len(), 2);
    assert_eq!(note::take(), (0, 2 + 2));
}

/// The columns of the key a lookup's or a made read's searches compare (section 5), by
/// `index::look_up` over each statement's conjuncts, and what a set's search reads
/// (`index::price_sets`), on `ab` (an index on `(a, b)`), `acb` (on `(a, c, b)`) and `abc`
/// (on `(a, b, c)`), each with a prefix of INTEGER: a bound's column one past the points;
/// a row bound's key cut to the index's next columns that are the row's, as the walk cuts
/// it (both of `(a, b)` on `ab`, `a` alone on `acb`); a row `BETWEEN`'s wider side; a set
/// one column past the points; a row set the run of the index's columns from the points
/// that are the row's (both on `ab`, `a` alone on `acb`, `b` and `c` after a point on
/// `abc`), which is the key its rule searches when the read opens.
#[test]
fn the_key_columns_of_a_bound_a_row_and_a_set() {
    use crate::sql::plan::block::Blocks;
    use crate::sql::plan::{Source, bound_of, index};
    let (_c, _magoi, db) = setup_tables("sql_searches_key_columns");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE ab (a INTEGER, b INTEGER, c INTEGER)",
        "CREATE INDEX ab_i ON ab (a, b)",
        "CREATE TABLE acb (a INTEGER, b INTEGER, c INTEGER)",
        "CREATE INDEX acb_i ON acb (a, c, b)",
        "CREATE TABLE abc (a INTEGER, b INTEGER, c INTEGER)",
        "CREATE INDEX abc_i ON abc (a, b, c)",
        "CREATE TABLE u (x INTEGER, y INTEGER)",
    ] {
        run(&mut tx, text).unwrap();
    }
    let among = Some((SearchReads::AmongOneValue, 10.0));
    let none = Some((SearchReads::None, 10.0));
    let cases = [
        ("ab", "a > 1", 1, None),
        ("ab", "a = 1", 1, None),
        ("ab", "a = 1 AND b > 2", 2, None),
        ("ab", "(a, b) > (1, 2)", 2, None),
        ("acb", "(a, b) > (1, 2)", 1, None),
        ("ab", "(a, b) BETWEEN (1, 2) AND (3, 4)", 2, None),
        (
            "ab",
            "(a, b) BETWEEN (1, 2) AND (3, 4) AND (a, b) < (2, 3)",
            2,
            None,
        ),
        ("ab", "a IN (SELECT x FROM u)", 1, Some(none)),
        ("ab", "a = 1 AND b IN (SELECT x FROM u)", 2, Some(among)),
        ("ab", "(a, b) IN (SELECT x, y FROM u)", 2, Some(among)),
        ("acb", "(a, b) IN (SELECT x, y FROM u)", 1, Some(none)),
        (
            "abc",
            "a = 1 AND (b, c) IN (SELECT x, y FROM u)",
            3,
            Some(among),
        ),
    ];
    for (table, where_text, columns, search) in cases {
        let text = format!("SELECT * FROM {table} WHERE {where_text}");
        let planned = bound_of(&tx, &crate::sql::prepare(&text).unwrap()).unwrap();
        let Blocks::One(block) = planned.blocks else {
            panic!("{text}");
        };
        let Source::Table(handle, _) = &block.sources[0] else {
            panic!("{text}");
        };
        let conjuncts: Vec<_> = block.conjuncts.iter().map(|c| &c.bound).collect();
        let collations = tx.db().collations();
        let mut looked =
            index::look_up(handle, 0, collations, &conjuncts, None, true).expect("an index");
        assert_eq!(looked.columns, columns, "{text}");
        index::price_sets(&mut looked.templates, handle, &looked.index, 10.0);
        let set = (looked.templates.iter())
            .find(|t| matches!(t.form, index::Form::Set { .. } | index::Form::RowSet { .. }));
        assert_eq!(set.map(|t| t.search), search, "{text}");
    }
}

/// An analysed table is picked by cost only where every candidate has a number of its own
/// (section 7's second fix, built in step 4 with section 5's rule): `p IN (1, 2) AND q =
/// 3` on 30 rows, nothing counted (four times a count of 8.8 is past the length), `p` of 2
/// values and `q` of 30, an index on each, the rule's pick the first, `_p`. Analysed with
/// its rows, each index has its rows a value, and `_q`'s 1 row is picked by cost over
/// `_p`'s 30; analysed while empty, statistics that hold no row give no number, nor does
/// an index built after `ANALYZE`, and the table is picked by the rule, where by cost the
/// guess (3 rows for `q`, 6 for `p`'s two points) or the analysed `_p`'s 30 would take
/// `_q`.
#[test]
fn an_analysed_table_by_cost_where_every_candidate_has_a_number() {
    let (_c, _magoi, db) = setup_tables("sql_searches_analysed");
    let mut tx = db.begin().unwrap();
    let rows = (1..=30)
        .map(|i| format!("({i}, {}, {i})", i % 2))
        .collect::<Vec<_>>()
        .join(", ");
    for (name, before) in [("filled", false), ("blank", true), ("late", false)] {
        run(
            &mut tx,
            &format!("CREATE TABLE {name} (id INTEGER PRIMARY KEY, p INTEGER, q INTEGER)"),
        )
        .unwrap();
        run(&mut tx, &format!("CREATE INDEX {name}_p ON {name} (p)")).unwrap();
        if name != "late" {
            run(&mut tx, &format!("CREATE INDEX {name}_q ON {name} (q)")).unwrap();
        }
        if before {
            run(&mut tx, &format!("ANALYZE {name}")).unwrap();
        }
        run(&mut tx, &format!("INSERT INTO {name} VALUES {rows}")).unwrap();
        if !before {
            run(&mut tx, &format!("ANALYZE {name}")).unwrap();
        }
        if name == "late" {
            run(&mut tx, &format!("CREATE INDEX {name}_q ON {name} (q)")).unwrap();
        }
    }
    let chosen = Choices::default();
    let text = |name: &str| format!("SELECT id FROM {name} WHERE p IN (1, 2) AND q = 3");
    assert_eq!(
        counted(&tx, &text("filled"), &chosen),
        (0, "filled_q".to_string())
    );
    assert_eq!(
        counted(&tx, &text("blank"), &chosen),
        (0, "blank_p".to_string())
    );
    assert_eq!(
        counted(&tx, &text("late"), &chosen),
        (0, "late_p".to_string())
    );
}
