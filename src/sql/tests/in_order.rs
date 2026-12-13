//! An order read, not sorted (`docs/sql-ordered-reads-plan.md`): the question every read is
//! asked (section 3), `order::held`'s six rules as a table of cases; a key read through its
//! class, and one the scope fixes, on one table; and a held table's read left whole by the
//! cuts (section 5), worked out by hand from the prices: a scan its length, a try `TRY`, a
//! held row `HOLD`.

use super::support::{Sim, check_text, plan_with, query, run, setup_tables};
use crate::model::tables::{Column, Index, Tx, Type, Value};
use crate::sql::exec::order::budget as order_budget;
use crate::sql::exec::{self, Factor, note};
use crate::sql::expr::Bound;
use crate::sql::plan::choose::{
    BY_ID, BY_LENGTH, HOLD, OUT_OF_ORDER, SEARCH_BY_LENGTH, SLOT, TRY, read_cost,
};
use crate::sql::plan::estimate::{self, Estimate};
use crate::sql::plan::order::{Facts, Holding, held};
use crate::sql::plan::{
    Access, Choices, Ids, InOrder, Key, LoopOrder, NewReads, Node, Reads, Rewrites, Tuning, Weigh,
};

/// `t`: `id`, `a`, `b` and `c` INTEGERs, `s` a TEXT in `binary`, `n` a TEXT in `nocase`.
fn columns() -> Vec<Column> {
    vec![
        Column::new("id", Type::Integer),
        Column::new("a", Type::Integer),
        Column::new("b", Type::Integer),
        Column::new("c", Type::Integer),
        Column::new("s", Type::Text),
        Column::new("n", Type::Text).collate("nocase"),
    ]
}

/// A key on the column at `p`, ascending or not, in `collation`.
fn key(p: usize, descending: bool, collation: Option<&str>) -> Key {
    Key {
        value: Bound::Column(p),
        collation: collation.map(str::to_string),
        descending,
    }
}

fn up(p: usize) -> Key {
    key(p, false, None)
}

fn down(p: usize) -> Key {
    key(p, true, None)
}

/// The count `held` gives, and the direction.
fn holding(count: usize, descending: Option<bool>) -> (usize, Option<bool>) {
    (count, descending)
}

/// A row of [`the_rules_of_held`].
type Case<'a> = (
    &'a Index,
    usize,
    Vec<usize>,
    Vec<Key>,
    &'a Facts,
    (usize, Option<bool>),
);

/// Section 3's six rules, each a row: the index, where the table starts in the row the
/// keys read, the positions every range fixes, the keys, the scope's facts, and what `held`
/// gives. Under no facts the four rules of before give every key or none, and a count of
/// every key is today's `Forward` or `Backward`, of none today's `None`.
#[test]
fn the_rules_of_held() {
    let columns = columns();
    let ab = Index::new("t_ab", &["a", "b"]);
    let b = Index::new("t_b", &["b"]);
    let s = Index::new("t_s", &["s"]);
    let n = Index::new("t_n", &["n"]);
    let none = Facts::default();
    let c_fixed = Facts {
        classes: Vec::new(),
        fixed: vec![(3, None)],
    };
    let a_fixed = Facts {
        classes: Vec::new(),
        fixed: vec![(1, None)],
    };
    let c_is_a = Facts {
        classes: vec![(None, vec![3, 1])],
        fixed: Vec::new(),
    };
    // A class in another collation than a key's: no class of the key's.
    let c_is_a_in_binary = Facts {
        classes: vec![(Some("binary".to_string()), vec![3, 1])],
        fixed: Vec::new(),
    };
    let s_is_n = Facts {
        classes: vec![(Some("nocase".to_string()), vec![4, 5])],
        fixed: Vec::new(),
    };
    let other = Facts {
        classes: vec![(None, vec![0, 7])],
        fixed: Vec::new(),
    };
    let s_nocase = key(4, false, Some("nocase"));
    let s_binary = key(4, false, Some("binary"));
    #[rustfmt::skip]
    let cases: Vec<Case<'_>> = vec![
        // Rules 1 to 4, as before: every key or none.
        (&ab, 0, vec![], vec![up(1)], &none, holding(1, Some(false))),
        (&ab, 0, vec![], vec![up(1), up(2)], &none, holding(2, Some(false))),
        (&ab, 0, vec![], vec![down(1), down(2)], &none, holding(2, Some(true))),
        (&ab, 0, vec![0], vec![up(1), up(2)], &none, holding(2, Some(false))),
        (&ab, 0, vec![0], vec![up(1)], &none, holding(1, None)),
        (&ab, 0, vec![], vec![up(1), up(1)], &none, holding(2, Some(false))),
        (&s, 0, vec![], vec![s_binary.clone()], &none, holding(1, Some(false))),
        // Rule 6: the first keys held, where rule 1, 3 or 4 fails at a key.
        (&ab, 0, vec![], vec![up(1), down(2)], &none, holding(1, Some(false))),
        (&ab, 0, vec![], vec![up(2)], &none, holding(0, None)),
        (&ab, 0, vec![], vec![up(1), up(3)], &none, holding(1, Some(false))),
        (&ab, 0, vec![], vec![up(1), up(3), up(2)], &none, holding(1, Some(false))),
        (&s, 0, vec![], vec![s_nocase.clone()], &none, holding(0, None)),
        // A key that is no bare column.
        (&ab, 0, vec![], vec![up(1), Key { value: Bound::Const(Value::Integer(1)), ..up(2) }],
            &none, holding(1, Some(false))),
        // Rule 2: a column the scope fixes in the key's collation is dropped, and counted.
        (&ab, 0, vec![], vec![up(3), up(1)], &c_fixed, holding(2, Some(false))),
        (&ab, 0, vec![], vec![up(3), up(1)], &none, holding(0, None)),
        // `WHERE a = 1 ORDER BY a, b, c` on an index of `b`, the proofs off: 2 held.
        (&b, 0, vec![], vec![up(1), up(2), up(3)], &a_fixed, holding(2, Some(false))),
        // Rule 5: a key stands for its class; a key of the class of an earlier one dropped.
        (&ab, 0, vec![], vec![up(3)], &c_is_a, holding(1, Some(false))),
        (&ab, 0, vec![], vec![up(3), up(2)], &c_is_a, holding(2, Some(false))),
        (&ab, 0, vec![], vec![up(1), up(3), up(2)], &c_is_a, holding(3, Some(false))),
        (&ab, 0, vec![0], vec![up(3), up(2)], &c_is_a, holding(2, Some(false))),
        (&ab, 0, vec![], vec![up(3)], &c_is_a_in_binary, holding(0, None)),
        // A class in `nocase` stands `s` in `nocase` for `n`, whose own collation it is;
        // in `binary` it is no class of `s`'s, and `t_n` holds nothing of it.
        (&n, 0, vec![], vec![s_nocase.clone()], &s_is_n, holding(1, Some(false))),
        (&n, 0, vec![], vec![s_binary.clone()], &s_is_n, holding(0, None)),
        // A key of another table, read through its class: the table starts at 6 in a
        // joined row whose first six columns are another's, its `a` at 7 equal to 0.
        (&ab, 6, vec![], vec![up(0)], &other, holding(1, Some(false))),
        (&ab, 6, vec![], vec![up(0)], &none, holding(0, None)),
    ];
    for (k, (index, start, fixed, keys, facts, want)) in cases.into_iter().enumerate() {
        let got: Holding = held(index, &columns, start, &fixed, &keys, facts);
        let got = (got.count, got.descending);
        assert_eq!(got, want, "case {k}: {} over {keys:?}", index.name());
    }
}

/// `t` of 20 rows: `a` the id over 2, `b` the same (so `a = b` keeps every row), `c` the id
/// modulo 3; an index on `a` and one on `c`. `u`, the same rows with no index.
fn tables(name: &str) -> (impl Sized, impl Sized, Tx<Sim>) {
    let (c, engine, db) = setup_tables(name);
    let mut tx = db.begin().unwrap();
    let rows: Vec<String> = (1..=20)
        .map(|i| format!("({i}, {}, {}, {})", i / 2, i / 2, i % 3))
        .collect();
    for text in [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, c INTEGER)".to_string(),
        "CREATE INDEX t_a ON t (a)".to_string(),
        "CREATE INDEX t_c ON t (c)".to_string(),
        format!("INSERT INTO t VALUES {}", rows.join(", ")),
        "CREATE TABLE u (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, c INTEGER)".to_string(),
        "INSERT INTO u SELECT * FROM t".to_string(),
    ] {
        run(&mut tx, &text).unwrap();
    }
    (c, engine, tx)
}

/// The index `text`'s plan of one table reads under `choices`, and its ids.
fn read_of(tx: &Tx<Sim>, text: &str, choices: &Choices) -> (String, Ids) {
    let plan = plan_with(tx, text, choices);
    check_text(&plan);
    match &plan.0 {
        Node::Query { access, .. } => match access {
            Access::Index { index, ids, .. } | Access::Made { index, ids, .. } => {
                (index.clone(), *ids)
            }
            Access::Scan => ("scan".to_string(), Ids::Any),
            Access::Merged(_) => ("merged".to_string(), Ids::Sorted),
            Access::Skipped(_) => ("skipped".to_string(), Ids::Sorted),
        },
        other => panic!("{text}: {other:?}"),
    }
}

/// The choices of the plan's sections all off, `rewrites` as given.
fn none(rewrites: Rewrites) -> Choices {
    Choices {
        rewrites,
        in_order: Some(InOrder::NONE),
        ..Choices::default()
    }
}

/// Rule 5 on one table: under `a = b`, `ORDER BY b` is held by `t_a`, read whole in its
/// order, where before it was a scan and a sort. The keys are the reference's, `u`'s.
#[test]
fn a_key_through_its_class() {
    let (_c, _magoi, mut tx) = tables("sql_in_order_class");
    let text = "SELECT id, b FROM t WHERE a = b ORDER BY b LIMIT 3";
    assert_eq!(
        read_of(&tx, text, &Choices::default()),
        ("t_a".to_string(), Ids::InIndexOrder)
    );
    assert_eq!(
        read_of(&tx, text, &none(Rewrites::On)),
        ("scan".to_string(), Ids::Any)
    );
    let rows = query(&mut tx, text);
    let reference = query(&mut tx, &text.replace("FROM t", "FROM u"));
    let b = |rows: &[Vec<Value>]| rows.iter().map(|r| r[1].clone()).collect::<Vec<_>>();
    assert_eq!(b(&rows), b(&reference));
    assert_eq!(rows.len(), 3);
}

/// Rule 2 on one table with no index the `WHERE` can take: `u2` has an index on `a` alone,
/// and `WHERE b = 3 ORDER BY b, a` with the proofs off keeps `b`, which the scope fixes:
/// read whole in `u2_a`'s order, where before the key on `b` left it a scan and a sort.
#[test]
fn a_key_the_scope_fixes_with_the_proofs_off() {
    let (_c, _magoi, mut tx) = tables("sql_in_order_fixed");
    for text in [
        "CREATE TABLE u2 (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, c INTEGER)",
        "CREATE INDEX u2_a ON u2 (a)",
        "INSERT INTO u2 SELECT * FROM t",
    ] {
        run(&mut tx, text).unwrap();
    }
    let text = "SELECT id, a FROM u2 WHERE b = 3 ORDER BY b, a DESC LIMIT 1";
    let conditions = Choices {
        rewrites: Rewrites::Conditions,
        ..Choices::default()
    };
    assert_eq!(
        read_of(&tx, text, &conditions),
        ("u2_a".to_string(), Ids::InReverseOrder)
    );
    assert_eq!(
        read_of(&tx, text, &none(Rewrites::Conditions)),
        ("scan".to_string(), Ids::Any)
    );
    // Rows 6 and 7 tie on `a`: which is given is the read's.
    let rows = query(&mut tx, text);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][1], Value::Integer(3));
}

/// Section 5: every cut leaves a held table's read whole. `p` (4 rows) and `q` (6), crossed:
/// `q` read first, 6, and `p` held, its read 4 and its hold 4 `HOLD`, whole, and 24 tries;
/// 24 rows. Under a `LIMIT` alone the tries are cut to the rows wanted, the hold and the
/// read not; under `EXISTS` the same, to one row.
#[test]
fn a_held_tables_read_is_left_whole() {
    let (_c, _magoi, mut tx) = tables("sql_in_order_whole");
    for text in [
        "CREATE TABLE p (id INTEGER PRIMARY KEY, v INTEGER)",
        "CREATE TABLE q (id INTEGER PRIMARY KEY, v INTEGER)",
        "INSERT INTO p VALUES (1, 1), (2, 2), (3, 3), (4, 4)",
        "INSERT INTO q VALUES (1, 1), (2, 2), (3, 3), (4, 4), (5, 5), (6, 6)",
    ] {
        run(&mut tx, text).unwrap();
    }
    let whole = 4.0 + 4.0 * HOLD;
    let cost = 6.0 + whole + TRY * 24.0;
    let close = |e: Estimate, rows: f64, cost: f64, whole: f64| {
        let near = |a: f64, b: f64| (a - b).abs() <= 1e-9 * b.max(1.0);
        assert!(
            near(e.rows, rows) && near(e.cost, cost) && near(e.whole, whole),
            "{e:?}: not {rows} rows at {cost}, {whole} whole"
        );
    };
    let estimated = |text: &str| {
        let plan = plan_with(
            &tx,
            &format!("EXPLAIN ESTIMATE {text}"),
            &Choices::default(),
        );
        estimate::of(&plan.0)
    };
    close(estimated("SELECT * FROM p, q"), 24.0, cost, whole);
    close(
        estimated("SELECT * FROM p, q LIMIT 2"),
        2.0,
        whole + (cost - whole) * 2.0 / 24.0,
        whole,
    );
    let plan = plan_with(
        &tx,
        "SELECT id FROM t WHERE EXISTS (SELECT 1 FROM p, q)",
        &Choices::default(),
    );
    let Node::Query {
        filter: Some(filter),
        ..
    } = &plan.0
    else {
        panic!("{plan:?}");
    };
    let subquery = super::support::subquery_of(filter);
    close(
        estimate::of(&subquery.node),
        24.0,
        whole + (cost - whole) / 24.0,
        whole,
    );
}

/// `users` of 200 rows (`age` the id modulo 20, `city` the id modulo 7) and `orders` of
/// 2,000, 10 a user (`at` the id, `total` the id modulo 97), an index on `(user_id, at)` and
/// one on `at`.
fn shop(name: &str) -> (impl Sized, impl Sized, Tx<Sim>) {
    let (c, engine, db) = setup_tables(name);
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT, age INTEGER, city INTEGER)",
        "CREATE INDEX users_age ON users (age)",
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER, at INTEGER, total INTEGER)",
        "CREATE INDEX orders_user ON orders (user_id, at)",
        "CREATE INDEX orders_at ON orders (at)",
    ] {
        run(&mut tx, text).unwrap();
    }
    let users: Vec<String> = (1..=200)
        .map(|i| format!("({i}, 'n{i}', {}, {})", i % 20, i % 7))
        .collect();
    run(
        &mut tx,
        &format!("INSERT INTO users VALUES {}", users.join(", ")),
    )
    .unwrap();
    let orders: Vec<String> = (1..=2_000)
        .map(|i| format!("({i}, {}, {i}, {})", (i - 1) % 200 + 1, i % 97))
        .collect();
    run(
        &mut tx,
        &format!("INSERT INTO orders VALUES {}", orders.join(", ")),
    )
    .unwrap();
    (c, engine, tx)
}

/// The plan of `text` under `choices`, its text and its estimate.
fn explained(tx: &Tx<Sim>, text: &str, choices: &Choices) -> (Vec<String>, Estimate) {
    let plan = plan_with(tx, &format!("EXPLAIN ESTIMATE {text}"), choices);
    check_text(&plan);
    let lines = plan.to_string().lines().map(str::to_string).collect();
    (lines, estimate::of(&plan.0))
}

/// The rows of `text` planned by `choices` and run at `factor`, with the one-row budget
/// where `one_row`, and the rows read by id and walked.
fn rows_read(
    tx: &mut Tx<Sim>,
    text: &str,
    choices: &Choices,
    factor: Factor,
    one_row: bool,
) -> (Vec<Vec<Value>>, (u64, u64)) {
    let plan = plan_with(tx, text, choices);
    check_text(&plan);
    note::take();
    let was = order_budget::set(one_row);
    let rows = exec::run_with(tx, plan, factor).unwrap().rows().to_vec();
    order_budget::set(was);
    (rows, note::take())
}

/// Every section of the plan off.
fn none_on() -> Choices {
    Choices {
        in_order: Some(InOrder::NONE),
        ..Choices::default()
    }
}

/// Sections 4 and 5: `ORDER BY u.id, o.at LIMIT 3` held by `orders_user` through the class
/// of `o.user_id = u.id`, read whole in its order, `users` looked up by id. Worked by hand:
/// the join gives 2,000 rows, one a row of `orders`, so 3 of its 2,000 are expected; the
/// first step a search of a table of 2,000 rows and 3 rows by id, 64 each; three lookups of
/// `users_pkey`, each a search of a table of 200 rows, 11, and a row by id. The bar, the
/// cheapest loops sorted, `orders` scanned and `users` held, is past 100,000 tries; at four
/// times the rows the read costs some 1,100, within it. Its budget is 12 rows of `orders`;
/// it reads 3 rows of each by id, and gives the sort's rows.
#[test]
fn a_join_read_in_its_keys_order() {
    let (_c, _magoi, mut tx) = shop("sql_in_order_join");
    let text = "SELECT u.name, o.at FROM users u JOIN orders o ON o.user_id = u.id \
                ORDER BY u.id, o.at LIMIT 3";
    // With lookups kept by their values (`docs/sql-new-reads-plan.md`, section 6) the same:
    // kept only on values analysed (its gate 1), and these tables are not.
    let (lines, estimate) = explained(&tx, text, &unkeyed());
    assert_eq!(explained(&tx, text, &unkeyed_kept()).0, lines);
    assert_eq!(
        lines,
        [
            "limit 3",
            "  sort u.id, o.at",
            "    join",
            "      gives up after: 12 rows of orders AS o, then:",
            "        scan orders AS o",
            "          columns: user_id, at",
            "        hold users AS u",
            "          columns: id, name",
            "          joining: o.user_id = u.id",
            "      search orders AS o",
            "        index orders_user: all",
            "        ids: index order",
            "        columns: user_id, at",
            "        estimate: 3 rows read (guessed), 3 kept, cost 208",
            "      lookup users AS u",
            "        index users_pkey, for each outer row: id = o.user_id",
            "        columns: id, name",
            "        estimate: for 3 outer rows, 1 rows read each (unique), 1 kept, cost 226",
            "      estimate: 3 rows, cost 433",
            "output: name TEXT = u.name, at INTEGER = o.at",
        ]
    );
    // Each slot read priced `SLOT` (`docs/sql-new-reads-plan.md`, section 2).
    let first = SEARCH_BY_LENGTH.at(2_000.0) + 3.0 * SLOT + 3.0 * BY_ID;
    let lookups = 3.0 * (SEARCH_BY_LENGTH.at(200.0) + SLOT + BY_ID);
    assert!(
        (estimate.cost - (first + lookups)).abs() < 1e-6,
        "{estimate:?}"
    );
    let chosen = unkeyed();
    let (rows, read) = rows_read(&mut tx, text, &chosen, Factor::Measured, false);
    let (sorted, _) = rows_read(&mut tx, text, &none_on(), Factor::Measured, false);
    assert_eq!(rows, sorted);
    assert_eq!(read, (6, 0));
    // A test's factors: 0 never gives up; `u64::MAX` gives up before the first row and
    // reads the fallback, the scan and the held table, sorted.
    let (at_zero, read) = rows_read(&mut tx, text, &chosen, Factor::Fixed(0), false);
    assert_eq!((at_zero, read), (sorted.clone(), (6, 0)));
    let (at_max, read) = rows_read(&mut tx, text, &chosen, Factor::Fixed(u64::MAX), false);
    assert_eq!(at_max, sorted);
    assert_eq!(read, (0, 2_200));
    // The one-row budget: one row of `orders` by id, then the fallback.
    let (one, read) = rows_read(&mut tx, text, &chosen, Factor::Fixed(0), true);
    assert_eq!(one, sorted);
    assert_eq!(read, (2, 2_200));
    // Backwards: `ORDER BY o.at DESC` through `orders_at`.
    let text = "SELECT u.name, o.at FROM users u JOIN orders o ON o.user_id = u.id \
                ORDER BY o.at DESC LIMIT 3";
    let (lines, _) = explained(&tx, text, &chosen);
    assert_eq!(
        lines[10..12],
        [
            "        index orders_at: all",
            "        ids: reverse index order"
        ]
    );
    let (rows, read) = rows_read(&mut tx, text, &chosen, Factor::Measured, false);
    let (sorted, _) = rows_read(&mut tx, text, &none_on(), Factor::Measured, false);
    assert_eq!(rows, sorted);
    assert_eq!(read, (6, 0));
    // With the plan's sections off, the sort.
    let (lines, _) = explained(&tx, text, &none_on());
    assert!(!lines.iter().any(|l| l.contains("gives up")), "{lines:#?}");
}

/// Section 5's margin: under `u.city = 3`, which keeps a twentieth of `users` by the guess,
/// the join gives 100 rows, so `ORDER BY o.at DESC LIMIT 10` expects 200 rows of `orders`,
/// each a row by id and a lookup, some 27,800, past the bar, `users` scanned and `orders`
/// looked up for its 10 rows, 6,758 (its slots read priced: `docs/sql-new-reads-plan.md`,
/// section 2): turned away. With the margin off it is taken, the
/// first way, `orders_at` backwards, and gives the same rows.
#[test]
fn the_margin_turns_a_join_away() {
    let (_c, _magoi, mut tx) = shop("sql_in_order_margin");
    let text = "SELECT u.name, o.at FROM users u JOIN orders o ON o.user_id = u.id \
                WHERE u.city = 3 ORDER BY o.at DESC LIMIT 10";
    let chosen = unkeyed();
    let (lines, estimate) = explained(&tx, text, &chosen);
    assert!(!lines.iter().any(|l| l.contains("gives up")), "{lines:#?}");
    assert!((estimate.cost - 6_758.0).abs() < 1.0, "{estimate:?}");
    // With the key: `orders` scanned and `users` held and keyed, some 2,900.
    let (lines, estimate) = explained(&tx, text, &Choices::default());
    assert!(
        lines
            .iter()
            .any(|l| l.trim() == "keyed by: o.user_id = u.id"),
        "{lines:#?}"
    );
    assert!((estimate.cost - 2_901.0).abs() < 1.0, "{estimate:?}");
    let unmargined = Choices {
        in_order: Some(InOrder {
            margin: false,
            ..InOrder::ALL
        }),
        ..unkeyed()
    };
    let (lines, _) = explained(&tx, text, &unmargined);
    assert!(
        lines.iter().any(|l| l.contains("ids: reverse index order")),
        "{lines:#?}"
    );
    let (rows, _) = rows_read(&mut tx, text, &unmargined, Factor::Measured, false);
    let (sorted, _) = rows_read(&mut tx, text, &chosen, Factor::Measured, false);
    assert_eq!(rows, sorted);
}

/// Section 6's second fallback: a conjunct that holds a subquery, which a second list of
/// reads would hold again, so the loops fall back on themselves sorted, within
/// `SAME_LOOPS_TIMES` bars; with the heuristic off, no read in order. The rows are the
/// sort's at every budget, the subquery's answers kept.
#[test]
fn the_same_loops_sorted() {
    let (_c, _magoi, mut tx) = shop("sql_in_order_same");
    let text = "SELECT u.name, o.at FROM users u JOIN orders o ON o.user_id = u.id \
                WHERE (SELECT count(*) FROM orders p WHERE p.user_id = u.id \
                AND p.total = o.total) > 0 ORDER BY o.at LIMIT 3";
    let (lines, _) = explained(&tx, text, &Choices::default());
    assert_eq!(
        lines[3..5],
        [
            "      gives up after: 24 rows of orders AS o, then:",
            "        the same loops, sorted"
        ]
    );
    let sorted = rows_read(&mut tx, text, &none_on(), Factor::Measured, false).0;
    for (factor, one_row) in [
        (Factor::Measured, false),
        (Factor::Fixed(0), true),
        (Factor::Fixed(u64::MAX), false),
    ] {
        let (rows, _) = rows_read(&mut tx, text, &Choices::default(), factor, one_row);
        assert_eq!(rows, sorted, "{factor:?} {one_row}");
    }
    let without = Choices {
        in_order: Some(InOrder {
            same_loops: false,
            ..InOrder::ALL
        }),
        ..Choices::default()
    };
    let (lines, _) = explained(&tx, text, &without);
    assert!(!lines.iter().any(|l| l.contains("gives up")), "{lines:#?}");
}

/// Section 14: under `EXISTS`, with stage 1's rewrites alone, `existing` clears the keys of
/// a join read in its keys' order and sets its count to 0; its budget and fallback stand,
/// and it runs, its text written.
#[test]
fn a_join_in_order_under_exists() {
    let (_c, _magoi, mut tx) = shop("sql_in_order_exists");
    let text = "SELECT count(*) FROM users v WHERE EXISTS (SELECT 1 FROM users u \
                JOIN orders o ON o.user_id = u.id WHERE u.id = v.id + 300 OR v.id > 0 \
                ORDER BY o.at LIMIT 2)";
    let conditions = Choices {
        rewrites: Rewrites::Conditions,
        ..Choices::default()
    };
    let plan = plan_with(&tx, text, &conditions);
    check_text(&plan);
    let debug = format!("{:?}", plan.0);
    assert!(
        debug.contains("keys_held: Some(KeysHeld { count: 0"),
        "{debug}"
    );
    assert_eq!(query(&mut tx, text), [vec![Value::Integer(200)]]);
    let was = order_budget::set(true);
    let rows = exec::run_with(&mut tx, plan, Factor::Measured)
        .unwrap()
        .rows()
        .to_vec();
    order_budget::set(was);
    assert_eq!(rows, [vec![Value::Integer(200)]]);
}

/// The lines of `EXPLAIN <text>` under `choices`, each trimmed.
fn trimmed(tx: &Tx<Sim>, text: &str, choices: &Choices) -> Vec<String> {
    let plan = plan_with(tx, &format!("EXPLAIN {text}"), choices);
    check_text(&plan);
    plan.to_string()
        .lines()
        .map(|l| l.trim().to_string())
        .collect()
}

/// Section 9: "the latest order of each user", a made read of `orders_user` under a
/// captured value, read backwards in the index's order, one row of each user's ten by id
/// where the sort reads all ten; the rows the sort's. On a table not analysed it is the
/// rule's, the executor's budget alone; with the section off, sorted.
#[test]
fn a_made_read_in_its_index_order() {
    let (_c, _magoi, mut tx) = shop("sql_in_order_made");
    let text = "SELECT u.id, (SELECT o.at FROM orders o WHERE o.user_id = u.id \
                ORDER BY o.at DESC LIMIT 1) FROM users u";
    let plan = plan_with(&tx, &format!("EXPLAIN {text}"), &Choices::default());
    let lines: Vec<String> = plan.to_string().lines().map(str::to_string).collect();
    assert!(
        lines.iter().any(|l| l.trim() == "ids: reverse index order"),
        "{lines:#?}"
    );
    assert!(!lines.iter().any(|l| l.contains("gives up")), "{lines:#?}");
    let (rows, read) = rows_read(&mut tx, text, &Choices::default(), Factor::Measured, false);
    let (sorted, read_sorted) = rows_read(&mut tx, text, &none_on(), Factor::Measured, false);
    assert_eq!(rows, sorted);
    assert_eq!(rows[0], [Value::Integer(1), Value::Integer(1_801)]);
    assert_eq!(read, (200, 200));
    assert_eq!(read_sorted.0 + read_sorted.1, 200 + 2_000);
    // At a factor of `u64::MAX` it gives up before its first row, onto its ranges sorted.
    let (rows, _) = rows_read(
        &mut tx,
        text,
        &Choices::default(),
        Factor::Fixed(u64::MAX),
        false,
    );
    assert_eq!(rows, sorted);
    let (rows, _) = rows_read(&mut tx, text, &Choices::default(), Factor::Fixed(0), true);
    assert_eq!(rows, sorted);
}

/// Section 9's heuristic, a made read weighed by statistics: once `orders` is analysed, a
/// user's orders are 10 rows a value, so the latest is read in order with a budget of
/// `EXPECTED_TIMES` rows, written; `big`, two users of 1,000 orders, under a filter the guess
/// says keeps one in 200, expects 200 rows by id, past the executor's budget, and is read
/// sorted from the start; with the weighing off, the rule's in order. At a statement's top
/// level, its block not estimated, it gathers the table's length and statistics itself.
#[test]
fn a_made_read_weighed_by_statistics() {
    let (_c, _magoi, mut tx) = shop("sql_in_order_made_weighed");
    for text in [
        "CREATE TABLE big (id INTEGER PRIMARY KEY, user_id INTEGER, at INTEGER, total INTEGER)",
        "CREATE INDEX big_user ON big (user_id, at)",
        "INSERT INTO big SELECT id, mod(id, 2) + 1, id, mod(id, 97) FROM orders",
        "ANALYZE",
    ] {
        run(&mut tx, text).unwrap();
    }
    let latest = "SELECT u.id, (SELECT o.at FROM orders o WHERE o.user_id = u.id \
                  ORDER BY o.at DESC LIMIT 1) FROM users u";
    let got = trimmed(&tx, latest, &Choices::default());
    assert!(
        got.iter()
            .any(|l| l == "gives up after: 4 rows, then: its ranges, sorted"),
        "{got:#?}"
    );
    let (rows, _) = rows_read(
        &mut tx,
        latest,
        &Choices::default(),
        Factor::Measured,
        false,
    );
    assert_eq!(
        rows,
        rows_read(&mut tx, latest, &none_on(), Factor::Measured, false).0
    );
    let filtered = "SELECT u.id, (SELECT b.at FROM big b WHERE b.user_id = u.id \
                    AND b.total = 5 ORDER BY b.at DESC LIMIT 1) FROM users u WHERE u.id < 3";
    let got = trimmed(&tx, filtered, &Choices::default());
    assert!(got.iter().any(|l| l == "ids: sorted"), "{got:#?}");
    let unweighed = Choices {
        in_order: Some(InOrder {
            made_weighed: false,
            ..InOrder::ALL
        }),
        ..Choices::default()
    };
    let got = trimmed(&tx, filtered, &unweighed);
    assert!(
        got.iter().any(|l| l == "ids: reverse index order"),
        "{got:#?}"
    );
    let (rows, _) = rows_read(
        &mut tx,
        filtered,
        &Choices::default(),
        Factor::Measured,
        false,
    );
    assert_eq!(
        rows,
        rows_read(&mut tx, filtered, &unweighed, Factor::Measured, false).0
    );
    // At the top level: the length and the statistics read for the weighing, beside those
    // the scalar subquery's block reads.
    let top = "SELECT at FROM orders WHERE user_id = (SELECT max(id) FROM users) \
               ORDER BY at DESC LIMIT 2";
    // The subquery's own block, estimated, reads one of each either way.
    for (choices, reads) in [(&Choices::default(), 2), (&unweighed, 1)] {
        note::lengths();
        note::statistics();
        let plan = plan_with(&tx, top, choices);
        assert_eq!((note::lengths(), note::statistics()), (reads, reads));
        let rows = exec::run(&mut tx, plan).unwrap().rows().to_vec();
        assert_eq!(rows, [[Value::Integer(2_000)], [Value::Integer(1_800)]]);
    }
}

/// Sections 7 and 9: a join whose first step is a made read in its index's order, where its
/// walk takes a template that never drops out (a point of a captured value); one whose walk
/// takes only a set, which may turn out a scan when it opens, is not read in order.
#[test]
fn a_join_whose_first_step_is_a_made_read() {
    let (_c, _magoi, mut tx) = shop("sql_in_order_made_join");
    run(&mut tx, "CREATE TABLE few (x INTEGER)").unwrap();
    run(&mut tx, "INSERT INTO few VALUES (3), (5)").unwrap();
    let unmargined = Choices {
        in_order: Some(InOrder {
            margin: false,
            ..InOrder::ALL
        }),
        ..Choices::default()
    };
    let text = "SELECT u.id, (SELECT w.name FROM orders o JOIN users w ON w.id = o.total \
                WHERE o.user_id = u.id ORDER BY o.at DESC LIMIT 1) FROM users u";
    let plan = plan_with(&tx, &format!("EXPLAIN {text}"), &unmargined);
    let text_of = plan.to_string();
    assert!(
        text_of.contains("index orders_user, made when the read opens: user_id = outer(id)")
            && text_of.contains("ids: reverse index order")
            && text_of.contains("gives up after"),
        "{text_of}"
    );
    let (rows, _) = rows_read(&mut tx, text, &unmargined, Factor::Measured, false);
    let (sorted, _) = rows_read(&mut tx, text, &none_on(), Factor::Measured, false);
    assert_eq!(rows, sorted);
    let (rows, _) = rows_read(&mut tx, text, &unmargined, Factor::Fixed(0), true);
    assert_eq!(rows, sorted);
    // A set alone in the walk: no read in order.
    let text = "SELECT o.at, w.name FROM orders o JOIN users w ON w.id = o.total \
                WHERE o.user_id IN (SELECT x FROM few) ORDER BY o.user_id LIMIT 3";
    let plan = plan_with(&tx, &format!("EXPLAIN {text}"), &unmargined);
    assert!(!plan.to_string().contains("gives up"), "{plan}");
}

/// `big` of 8,000 rows: `a` the id less one over 4 (runs of 4), `b` the id times 7 modulo 13
/// (no two alike in a run), `c` the id modulo 5; an index on `a`. `wide`, the same rows, an
/// index on `b`.
fn runs_tables(name: &str) -> (impl Sized, impl Sized, Tx<Sim>) {
    let (c, engine, mut tx) = shop(name);
    for text in [
        "CREATE TABLE big (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, c INTEGER)",
        "CREATE INDEX big_a ON big (a)",
        "INSERT INTO big SELECT id, (id - 1) / 4, mod(id * 7, 13), mod(id, 5) FROM orders",
        "INSERT INTO big SELECT id + 2000, (id + 1999) / 4, mod((id + 2000) * 7, 13), \
         mod(id + 2000, 5) FROM big",
        "INSERT INTO big SELECT id + 4000, (id + 3999) / 4, mod((id + 4000) * 7, 13), \
         mod(id + 4000, 5) FROM big",
        "CREATE TABLE wide (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, c INTEGER)",
        "CREATE INDEX wide_b ON wide (b)",
        "INSERT INTO wide SELECT * FROM big",
    ] {
        run(&mut tx, text).unwrap();
    }
    (c, engine, tx)
}

/// Section 8 on one table: `ORDER BY a, b LIMIT 3` on an index of `a` alone, read whole in
/// `a`'s order, each run of one `a` sorted by `b`. Not analysed, a run is the guess, 10 rows:
/// 13 rows expected, at four times them some 3,350, past `ON_A_GUESS` of the scan's 8,000
/// (2,000): sorted. Analysed, a run is 4 rows a value: 7 rows expected, some 1,800 at the
/// margin, within the scan's: in order, the first run's 4 rows and the next's first read by
/// id. With the heuristic off, a guessed run is never taken; with the section off, sorted.
#[test]
fn an_index_that_holds_the_first_keys() {
    let (_c, _magoi, mut tx) = runs_tables("sql_in_order_runs");
    let text = "SELECT id, a, b FROM big ORDER BY a, b LIMIT 3";
    let chosen = Choices::default();
    let guessed = trimmed(&tx, text, &chosen);
    assert!(
        !guessed.iter().any(|l| l.starts_with("in order")),
        "{guessed:#?}"
    );
    // With a looser guess margin it would be taken: the heuristic is what turns it away.
    run(&mut tx, "ANALYZE big").unwrap();
    let got = trimmed(&tx, text, &chosen);
    assert_eq!(
        got[..6],
        [
            "limit 3",
            "sort a, b",
            "in order: the first 1 of 2 keys",
            "search big",
            "index big_a: all",
            "ids: index order"
        ]
    );
    let (rows, read) = rows_read(&mut tx, text, &chosen, Factor::Measured, false);
    let (sorted, _) = rows_read(&mut tx, text, &none_on(), Factor::Measured, false);
    assert_eq!(rows, sorted);
    assert_eq!(read, (5, 0));
    // Every budget gives the sort's rows.
    for (factor, one_row) in [(Factor::Fixed(0), true), (Factor::Fixed(u64::MAX), false)] {
        let (rows, _) = rows_read(&mut tx, text, &chosen, factor, one_row);
        assert_eq!(rows, sorted, "{factor:?} {one_row}");
    }
    let off = Choices {
        in_order: Some(InOrder {
            runs: false,
            ..InOrder::ALL
        }),
        ..Choices::default()
    };
    let got = trimmed(&tx, text, &off);
    assert!(!got.iter().any(|l| l.starts_with("in order")), "{got:#?}");
    // A candidate: `a > 100` takes `big_a`, which holds the first key under it.
    let text = "SELECT id, a, b FROM big WHERE a > 100 ORDER BY a, b DESC LIMIT 3";
    let got = trimmed(&tx, text, &chosen);
    assert!(
        got.iter().any(|l| l == "in order: the first 1 of 2 keys"),
        "{got:#?}"
    );
    let (rows, _) = rows_read(&mut tx, text, &chosen, Factor::Measured, false);
    assert_eq!(
        rows,
        rows_read(&mut tx, text, &none_on(), Factor::Measured, false).0
    );
    // A guessed run taken by the wider margin, on a table not analysed of 20,000 rows.
    for text in [
        "CREATE TABLE huge (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER)",
        "CREATE INDEX huge_a ON huge (a)",
        "INSERT INTO huge SELECT id, a, b FROM big",
        "INSERT INTO huge SELECT id + 8000, a + 2000, b FROM big",
        "INSERT INTO huge SELECT id + 16000, a + 4000, b FROM big WHERE id <= 4000",
    ] {
        run(&mut tx, text).unwrap();
    }
    let text = "SELECT id, a, b FROM huge ORDER BY a, b LIMIT 3";
    let got = trimmed(&tx, text, &chosen);
    assert!(
        got.iter().any(|l| l == "in order: the first 1 of 2 keys"),
        "{got:#?}"
    );
    let unguessed = Choices {
        in_order: Some(InOrder {
            guesses: false,
            ..InOrder::ALL
        }),
        ..Choices::default()
    };
    let got = trimmed(&tx, text, &unguessed);
    assert!(!got.iter().any(|l| l.starts_with("in order")), "{got:#?}");
    let (rows, _) = rows_read(&mut tx, text, &chosen, Factor::Measured, false);
    assert_eq!(
        rows,
        rows_read(&mut tx, text, &none_on(), Factor::Measured, false).0
    );
}

/// The review's case, its shape: `WHERE c = 1 ORDER BY c, b, a LIMIT 5` on `keyed`, an index
/// of `b` (one row a value) and one of `c` (five values), the proofs off: the scope fixes
/// `c`, so `keyed_b` read whole holds 2 of the 3 keys, its runs `b`'s, weighed against
/// `keyed_c`'s range sorted and taken. And under `EXISTS`, with stage 1's rewrites alone,
/// its count cleared to 0 by `existing`, run.
#[test]
fn the_first_keys_past_a_fixed_one() {
    let (_c, _magoi, mut tx) = runs_tables("sql_in_order_runs_fixed");
    for text in [
        "CREATE TABLE keyed (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, c INTEGER)",
        "CREATE INDEX keyed_b ON keyed (b)",
        "CREATE INDEX keyed_c ON keyed (c)",
        "INSERT INTO keyed SELECT id, a, id, c FROM big",
        "ANALYZE keyed",
    ] {
        run(&mut tx, text).unwrap();
    }
    let conditions = Choices {
        rewrites: Rewrites::Conditions,
        ..Choices::default()
    };
    let text = "SELECT id, a, b, c FROM keyed WHERE c = 1 ORDER BY c, b, a LIMIT 5";
    let got = trimmed(&tx, text, &conditions);
    assert!(
        got.iter().any(|l| l == "in order: the first 2 of 3 keys"),
        "{got:#?}"
    );
    let (rows, _) = rows_read(&mut tx, text, &conditions, Factor::Measured, false);
    let none = Choices {
        rewrites: Rewrites::Conditions,
        in_order: Some(InOrder::NONE),
        ..Choices::default()
    };
    assert_eq!(
        rows,
        rows_read(&mut tx, text, &none, Factor::Measured, false).0
    );
    let text = "SELECT count(*) FROM users WHERE EXISTS \
                (SELECT 1 FROM keyed WHERE c = 1 ORDER BY c, b, a LIMIT 2)";
    let plan = plan_with(&tx, text, &conditions);
    check_text(&plan);
    assert!(format!("{plan:?}").contains("held: 0"), "{plan:?}");
    let rows = exec::run(&mut tx, plan).unwrap().rows().to_vec();
    assert_eq!(rows, [vec![Value::Integer(200)]]);
}

/// Section 8 in a join: `ORDER BY u.id, o.total`, which `users_pkey` holds the first of:
/// `users` read in its order, `orders` looked up, each user's orders a run of the joined
/// rows, sorted by `total`; the rows the sort's at every budget.
#[test]
fn a_join_that_holds_the_first_keys() {
    let (_c, _magoi, mut tx) = shop("sql_in_order_runs_join");
    let text = "SELECT u.id, o.total FROM users u JOIN orders o ON o.user_id = u.id \
                ORDER BY u.id, o.total LIMIT 3";
    let got = trimmed(&tx, text, &unkeyed());
    assert!(
        got.iter().any(|l| l == "in order: the first 1 of 2 keys")
            && got.iter().any(|l| l == "index users_pkey: all"),
        "{got:#?}"
    );
    keyed_sorted(&tx, text, "keyed by: o.user_id = u.id");
    let (sorted, _) = rows_read(&mut tx, text, &none_on(), Factor::Measured, false);
    for (factor, one_row) in [
        (Factor::Measured, false),
        (Factor::Fixed(0), true),
        (Factor::Fixed(u64::MAX), false),
    ] {
        let (rows, _) = rows_read(&mut tx, text, &unkeyed(), factor, one_row);
        assert_eq!(rows, sorted, "{factor:?} {one_row}");
    }
}

/// Section 10: a read of one table in an index's order that gives up carries on. On `big`
/// (8,000 rows, `a` in runs of 4), `WHERE c = 1 ORDER BY a DESC LIMIT 5 OFFSET 3` read
/// backwards through `big_a`, `c = 1` keeping one row in five, at a factor of 0 under the
/// one-row budget: one row read by id, then the fallback, the scan, passes over it; its rows
/// those of the read that starts again and of the sort. An offset past the rows kept: the
/// first read kept none, so the fallback's offset is the whole. A read that holds the first
/// keys: the run in hand is read again. With the section off, the fallback reads every row.
#[test]
fn a_read_that_gives_up_carries_on() {
    let (_c, _magoi, mut tx) = runs_tables("sql_in_order_carried");
    run(&mut tx, "ANALYZE big").unwrap();
    let off = Choices {
        in_order: Some(InOrder {
            carried: false,
            margin: false,
            ..InOrder::ALL
        }),
        ..Choices::default()
    };
    let unmargined = Choices {
        in_order: Some(InOrder {
            margin: false,
            ..InOrder::ALL
        }),
        ..Choices::default()
    };
    for text in [
        "SELECT id, a FROM big WHERE c = 1 ORDER BY a DESC, id DESC LIMIT 5 OFFSET 3",
        "SELECT id, a, b FROM big WHERE c < 4 ORDER BY a, b LIMIT 6 OFFSET 2",
        "SELECT id, a, b FROM big ORDER BY a, b DESC LIMIT 3 OFFSET 1",
    ] {
        let (sorted, _) = rows_read(&mut tx, text, &none_on(), Factor::Measured, false);
        for choices in [&Choices::default(), &unmargined] {
            for (factor, one_row) in [
                (Factor::Fixed(0), true),
                (Factor::Fixed(u64::MAX), false),
                (Factor::Measured, true),
            ] {
                let (rows, _) = rows_read(&mut tx, text, choices, factor, one_row);
                assert_eq!(rows, sorted, "{text} {factor:?} {one_row}");
            }
        }
    }
    // What is read: one row by id, the run in hand when it gives up, not final, so nothing
    // passed over; then the fallback, the index read whole, a scan of the 8,000 rows, either
    // way (the review's: not its ids sorted). `id` is no column of `big_a`: it holds the
    // first of the two keys.
    let text = "SELECT id FROM big WHERE c = 1 ORDER BY a, id LIMIT 3";
    let plan = trimmed(&tx, text, &unmargined);
    assert!(
        plan.iter().any(|l| l == "in order: the first 1 of 2 keys"),
        "{plan:#?}"
    );
    let (carried, read) = rows_read(&mut tx, text, &unmargined, Factor::Fixed(0), true);
    let (again, read_again) = rows_read(&mut tx, text, &off, Factor::Fixed(0), true);
    assert_eq!(carried, again);
    assert_eq!((read, read_again), ((1, 8_000), (1, 8_000)));
    // A read that holds every key, the rule's (the heuristics plan's margin off), its
    // fallback its own range sorted: `a < 100`, 400 rows, backwards; the first row read,
    // id 400, is not kept, and the fallback passes over it, 399 by id at a factor of 0,
    // where with the section off it reads all 400 again.
    let rule = |carried: bool| Choices {
        tuning: Some(Tuning {
            ordered: false,
            ..Tuning::ALL
        }),
        in_order: Some(InOrder {
            carried,
            ..InOrder::ALL
        }),
        ..Choices::default()
    };
    let text = "SELECT id FROM big WHERE a < 100 AND c = 1 ORDER BY a DESC LIMIT 3";
    assert!(
        trimmed(&tx, text, &rule(true))
            .iter()
            .any(|l| l == "ids: reverse index order"),
        "{text}"
    );
    let (carried, read) = rows_read(&mut tx, text, &rule(true), Factor::Fixed(0), true);
    let (again, read_again) = rows_read(&mut tx, text, &rule(false), Factor::Fixed(0), true);
    assert_eq!(carried, again);
    assert_eq!((read, read_again), ((400, 0), (401, 0)));
    // An offset past the rows kept: the first row read is not kept (`c` of id 1 is 1, of
    // the next rows 2, 3, 4): the window's offset passes to the fallback whole.
    let text = "SELECT id FROM big WHERE c = 0 ORDER BY a, id LIMIT 2 OFFSET 3";
    let (rows, _) = rows_read(&mut tx, text, &unmargined, Factor::Fixed(0), true);
    assert_eq!(
        rows,
        rows_read(&mut tx, text, &none_on(), Factor::Measured, false).0
    );
}

/// The review's cases and the advisor's, each its own check: an index that holds every key
/// is the order's, never weighed against one that holds the first of them; an `ALL` over no
/// rows alone in a made first step's walk is no read in order, and after a point it is; a
/// join in order whose `FROM` holds a subquery holds its plan once; and a counted range on
/// a table not analysed that holds the first keys takes the wider margin, its run a guess.
#[test]
fn the_cases_of_the_reviews() {
    let (_c, _magoi, mut tx) = runs_tables("sql_in_order_reviews");
    for text in [
        "CREATE TABLE both (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER)",
        "CREATE INDEX both_a ON both (a)",
        "CREATE INDEX both_ab ON both (a, b)",
        "INSERT INTO both SELECT id, a, b FROM big",
        "ANALYZE both",
        "CREATE TABLE none (x INTEGER)",
    ] {
        run(&mut tx, text).unwrap();
    }
    let text = "SELECT id, a, b FROM both ORDER BY a, b LIMIT 3";
    let got = trimmed(&tx, text, &Choices::default());
    assert!(
        got.iter().any(|l| l == "index both_ab: all")
            && !got.iter().any(|l| l.starts_with("in order")),
        "{got:#?}"
    );
    let unmargined = Choices {
        in_order: Some(InOrder {
            margin: false,
            ..InOrder::ALL
        }),
        ..Choices::default()
    };
    // An `ALL` over no rows alone in the made first step's walk: it may open a scan.
    let alone = "SELECT u.id, (SELECT w.name FROM orders o JOIN users w ON w.id = o.total \
                 WHERE o.user_id > ALL (SELECT x FROM none) AND o.at < u.id \
                 ORDER BY o.user_id LIMIT 1) FROM users u WHERE u.id < 3";
    let after = "SELECT u.id, (SELECT w.name FROM orders o JOIN users w ON w.id = o.total \
                 WHERE o.user_id = u.id AND o.at > ALL (SELECT x FROM none) \
                 ORDER BY o.at LIMIT 1) FROM users u WHERE u.id < 3";
    for (text, in_order) in [(alone, false), (after, true)] {
        let plan = plan_with(&tx, &format!("EXPLAIN {text}"), &unmargined).to_string();
        assert_eq!(plan.contains("gives up after"), in_order, "{plan}");
        let (rows, _) = rows_read(&mut tx, text, &unmargined, Factor::Fixed(0), true);
        assert_eq!(
            rows,
            rows_read(&mut tx, text, &none_on(), Factor::Measured, false).0
        );
    }
    // A subquery in `FROM`, not merged (the merges off): its plan held once, by its step.
    let proofs = Choices {
        rewrites: Rewrites::Proofs,
        ..unmargined.clone()
    };
    let text = "SELECT u.id, o.at FROM users u JOIN (SELECT * FROM orders WHERE total > 5) o \
                ON o.user_id = u.id ORDER BY u.id, o.at LIMIT 3";
    let plan = plan_with(&tx, text, &proofs);
    check_text(&plan);
    let debug = format!("{:?}", plan.0);
    assert!(debug.contains("keys_held: Some"), "{debug}");
    assert_eq!(debug.matches("Derived {").count(), 1, "{debug}");
    let (rows, _) = rows_read(&mut tx, text, &proofs, Factor::Fixed(0), true);
    let none = Choices {
        rewrites: Rewrites::Proofs,
        in_order: Some(InOrder::NONE),
        ..Choices::default()
    };
    assert_eq!(
        rows,
        rows_read(&mut tx, text, &none, Factor::Measured, false).0
    );
    // A counted range on `big`, not analysed: `a > 100` counted, its run guessed, the wider
    // margin turns it away; analysed, its run read, the margin takes it.
    let counted = Choices {
        counts: Some(crate::sql::plan::Counts::Always),
        ..Choices::default()
    };
    let text = "SELECT id, a, b FROM big WHERE a > 100 ORDER BY a, b LIMIT 3";
    let got = trimmed(&tx, text, &counted);
    assert!(!got.iter().any(|l| l.starts_with("in order")), "{got:#?}");
    run(&mut tx, "ANALYZE big").unwrap();
    let got = trimmed(&tx, text, &counted);
    assert!(
        got.iter().any(|l| l == "in order: the first 1 of 2 keys"),
        "{got:#?}"
    );
}

/// `shop` with `customers`: `code` a NOT NULL INTEGER, unique by `customers_code`, and
/// `name` by `customers_name`, not unique; 200 rows, each of `orders`' users.
fn customers(name: &str) -> (impl Sized, impl Sized, Tx<Sim>) {
    let (c, engine, mut tx) = shop(name);
    for text in [
        "CREATE TABLE customers (id INTEGER PRIMARY KEY, code INTEGER NOT NULL, name TEXT)",
        "CREATE UNIQUE INDEX customers_code ON customers (code)",
        "CREATE INDEX customers_name ON customers (name)",
    ] {
        run(&mut tx, text).unwrap();
    }
    let rows: Vec<String> = (1..=200)
        .map(|i| format!("({i}, {}, 'c{}')", (i * 37) % 211, i % 50))
        .collect();
    run(
        &mut tx,
        &format!("INSERT INTO customers VALUES {}", rows.join(", ")),
    )
    .unwrap();
    (c, engine, tx)
}

/// Whether a plan's trimmed lines hold a lookup in its index's order, a chain's link.
fn a_link(lines: &[String]) -> bool {
    (lines.windows(2))
        .any(|w| w[0].ends_with("for each outer row: user_id = c.id") && w[1].starts_with("ids:"))
}

/// Section 7: `ORDER BY c.code, o.at LIMIT 5`, which no index of one table holds. A chain:
/// `customers_code` holds `c.code`, a key of `customers`, and `orders` is looked up through
/// `orders_user`, `user_id` fixed by the outer row, read in its order, which holds `o.at`.
/// Worked by hand: the join gives 2,000 rows, ten a customer, so 1 row of `customers` is
/// expected, a search of a table of 200 rows and a row by id; its lookup a search of a table
/// of 2,000 rows and ten rows by id, out of id order priced as in it (`OUT_OF_ORDER` is 1
/// up to 300,000 rows). It reads one customer and five orders by id. Each link has its own
/// direction: `c.code DESC, o.at`. At the test's factors and under the one-row budget, the
/// fallback gives the sort's rows; with a conjunct that holds a subquery the fallback is
/// the same loops sorted, the chain's lookup sorted in them. Not a chain: `c.name` is not a
/// key, and with the section
/// off the lookup is sorted (`customers_code` holds the first key).
#[test]
fn a_chain_past_the_first_table() {
    let (_c, _magoi, mut tx) = customers("sql_in_order_chain");
    let text = "SELECT c.code, o.at FROM customers c JOIN orders o ON o.user_id = c.id                 ORDER BY c.code, o.at LIMIT 5";
    // With lookups kept by their values (`docs/sql-new-reads-plan.md`, section 6) the same:
    // kept only on values analysed (its gate 1), and these tables are not.
    let (lines, estimate) = explained(&tx, text, &unkeyed());
    assert_eq!(explained(&tx, text, &unkeyed_kept()).0, lines);
    assert_eq!(
        lines,
        [
            "limit 5",
            "  sort c.code, o.at",
            "    join",
            "      gives up after: 4 rows of customers AS c, then:",
            "        scan orders AS o",
            "          columns: user_id, at",
            "        hold customers AS c",
            "          columns: id, code",
            "          joining: o.user_id = c.id",
            "      search customers AS c",
            "        index customers_code: all",
            "        ids: index order",
            "        columns: id, code",
            "        estimate: 1 rows read (guessed), 1 kept, cost 76",
            "      lookup orders AS o",
            "        index orders_user, for each outer row: user_id = c.id",
            "        ids: index order",
            "        columns: user_id, at",
            "        estimate: for 1 outer rows, 10 rows read each (guessed), 10 kept, cost 656",
            "      estimate: 5 rows, cost 731",
            "output: code INTEGER = c.code, at INTEGER = o.at",
        ]
    );
    let first = SEARCH_BY_LENGTH.at(200.0) + SLOT + BY_ID;
    let lookup = SEARCH_BY_LENGTH.at(2_000.0) + 10.0 * SLOT + 10.0 * BY_ID;
    assert!(
        (estimate.cost - (first + lookup)).abs() < 1e-6,
        "{estimate:?}"
    );
    let chosen = unkeyed();
    let (sorted, _) = rows_read(&mut tx, text, &none_on(), Factor::Measured, false);
    let (rows, read) = rows_read(&mut tx, text, &chosen, Factor::Measured, false);
    assert_eq!(rows, sorted);
    assert_eq!(read, (6, 0));
    for (factor, one_row) in [(Factor::Fixed(0), true), (Factor::Fixed(u64::MAX), false)] {
        let (rows, _) = rows_read(&mut tx, text, &chosen, factor, one_row);
        assert_eq!(rows, sorted, "{factor:?} {one_row}");
    }
    // Each link its own direction.
    let text = "SELECT c.code, o.at FROM customers c JOIN orders o ON o.user_id = c.id                 ORDER BY c.code DESC, o.at LIMIT 5";
    let (lines, _) = explained(&tx, text, &chosen);
    assert_eq!(
        [&lines[11][..], &lines[16][..]],
        [
            "        ids: reverse index order",
            "        ids: index order"
        ]
    );
    let (sorted, _) = rows_read(&mut tx, text, &none_on(), Factor::Measured, false);
    let (rows, read) = rows_read(&mut tx, text, &chosen, Factor::Measured, false);
    assert_eq!(rows, sorted);
    assert_eq!(read, (6, 0));
    // A conjunct that holds a subquery: the same loops sorted fall back, the chain's lookup
    // sorted in them, under the one-row budget.
    let text = "SELECT c.code, o.at FROM customers c JOIN orders o ON o.user_id = c.id \
                WHERE (SELECT count(*) FROM orders p WHERE p.user_id = c.id \
                AND p.total = o.total) > 0 ORDER BY c.code DESC, o.at DESC LIMIT 4 OFFSET 1";
    let lines = trimmed(&tx, text, &chosen);
    assert!(
        a_link(&lines) && lines.iter().any(|l| l == "the same loops, sorted"),
        "{lines:#?}"
    );
    let (sorted, _) = rows_read(&mut tx, text, &none_on(), Factor::Measured, false);
    for (factor, one_row) in [
        (Factor::Measured, false),
        (Factor::Fixed(0), true),
        (Factor::Fixed(u64::MAX), false),
    ] {
        let (rows, _) = rows_read(&mut tx, text, &chosen, factor, one_row);
        assert_eq!(rows, sorted, "{factor:?} {one_row}");
    }
    // Not a chain: `c.name` is not a key of `customers`.
    let text = "SELECT c.name, o.at FROM customers c JOIN orders o ON o.user_id = c.id                 ORDER BY c.name, o.at LIMIT 5";
    let lines = trimmed(&tx, text, &chosen);
    assert!(!a_link(&lines), "{lines:#?}");
    // The section off: no chain.
    let off = Choices {
        in_order: Some(InOrder {
            chains: false,
            ..InOrder::ALL
        }),
        ..unkeyed()
    };
    let text = "SELECT c.code, o.at FROM customers c JOIN orders o ON o.user_id = c.id                 ORDER BY c.code, o.at LIMIT 5";
    let lines = trimmed(&tx, text, &off);
    assert!(!a_link(&lines), "{lines:#?}");
    let (rows, _) = rows_read(&mut tx, text, &off, Factor::Measured, false);
    assert_eq!(
        rows,
        rows_read(&mut tx, text, &none_on(), Factor::Measured, false).0
    );
}

/// The plan of `customers`' chain, `ORDER BY c.code, o.at LIMIT 5`, the lengths given
/// (`customers` and `orders` `lengths`) and priced by them (`Tuning::ALL`), with the
/// sections `in_order` says: its lines trimmed and its cost.
fn chain_at(tx: &Tx<Sim>, lengths: [u64; 2], in_order: InOrder) -> (Vec<String>, f64) {
    chain_limit(tx, lengths, in_order, 5)
}

/// [`chain_at`] under `LIMIT limit`.
fn chain_limit(
    tx: &Tx<Sim>,
    lengths: [u64; 2],
    in_order: InOrder,
    limit: u64,
) -> (Vec<String>, f64) {
    let text = format!(
        "SELECT c.code, o.at FROM customers c JOIN orders o ON o.user_id = c.id \
         ORDER BY c.code, o.at LIMIT {limit}"
    );
    let text = text.as_str();
    let choices = Choices {
        lengths: Some(lengths.to_vec()),
        tuning: Some(Tuning::ALL),
        in_order: Some(in_order),
        ..Choices::default()
    };
    let (lines, estimate) = explained(tx, text, &choices);
    let lines = lines.iter().map(|l| l.trim().to_string()).collect();
    (lines, estimate.cost)
}

/// A chain's lookup line for one outer row of `rows` rows by the guess, in a table of
/// `length` rows, its rows by id `times` dearer than in id order: a search, and the rows by
/// id with no cap.
fn chain_line(length: f64, rows: f64, times: f64) -> String {
    let cost = SEARCH_BY_LENGTH.at(length) + rows * BY_LENGTH.at(length).round() * times;
    format!("estimate: for 1 outer rows, {rows} rows read each (guessed), {rows} kept, cost {cost}")
}

/// Section 7's heuristic, `OUT_OF_ORDER`, at its number's two sides, the lengths given:
/// at 300,000 rows of `orders` the chain's rows by id are priced as in id order, heuristic
/// on or off; at 1,000,000 twice as dear (gate 2), so that a chain stopping inside its first
/// outer row (`LIMIT 5`, ten orders a customer by the guess) is still taken, its lookup
/// priced so, and one of three outer rows (`LIMIT 25`) is not: the way that holds the first
/// key, its lookups sorted, is the least; with the heuristic off, the chain, priced as in id
/// order.
#[test]
fn a_chain_priced_by_the_tables_length() {
    let (_c, _magoi, tx) = customers("sql_in_order_chain_priced");
    let off = InOrder {
        out_of_order: false,
        ..InOrder::ALL
    };
    let (on_lines, at_300k) = chain_at(&tx, [200, 300_000], InOrder::ALL);
    assert!(
        a_link(&on_lines) && on_lines.contains(&chain_line(300_000.0, 10.0, 1.0)),
        "{on_lines:#?}"
    );
    assert_eq!(chain_at(&tx, [200, 300_000], off), (on_lines, at_300k));
    // The first step's cost, the same at both lengths of `orders`.
    let first = at_300k - SEARCH_BY_LENGTH.at(300_000.0) - 10.0 * BY_LENGTH.at(300_000.0);
    let length = 1_000_000.0;
    let (lines, _) = chain_at(&tx, [200, 1_000_000], InOrder::ALL);
    assert!(
        a_link(&lines) && lines.contains(&chain_line(length, 10.0, OUT_OF_ORDER.at(length))),
        "{lines:#?}"
    );
    assert_eq!(OUT_OF_ORDER.at(length), 2.0);
    let (lines, _) = chain_limit(&tx, [200, 1_000_000], InOrder::ALL, 25);
    assert!(
        !a_link(&lines) && lines.iter().any(|l| l == "in order: the first 1 of 2 keys"),
        "{lines:#?}"
    );
    let (lines, cost) = chain_at(&tx, [200, 1_000_000], off);
    assert!(
        a_link(&lines) && lines.contains(&chain_line(length, 10.0, 1.0)),
        "{lines:#?}"
    );
    let line = chain_line(length, 10.0, 1.0);
    let lookup: f64 = line.rsplit(' ').next().unwrap().parse().unwrap();
    assert_eq!(cost, first + lookup);
}

/// The second review's case: a chain's lookup of more rows than a walk of its table would
/// cost, priced without the cap. `customers` given 10 rows and `orders` 400, ten a
/// customer by the guess, whose rows by id cost more than a walk of the 400: the chain's
/// ten rows by id at their price (the margin off, the chain the first way), more than the
/// same read priced sorted (`read_cost`, capped at the table's length).
#[test]
fn a_chains_lookup_is_not_capped() {
    let (_c, _magoi, tx) = customers("sql_in_order_chain_cap");
    let forced = InOrder {
        margin: false,
        ..InOrder::ALL
    };
    let (lines, _) = chain_at(&tx, [10, 400], forced);
    let line = chain_line(400.0, 10.0, 1.0);
    assert!(a_link(&lines) && lines.contains(&line), "{lines:#?}");
    let chain: f64 = line.rsplit(' ').next().unwrap().parse().unwrap();
    let search = SEARCH_BY_LENGTH.at(400.0);
    let sorted = read_cost(Tuning::ALL, 400.0, Some(1.0), 10.0, search);
    assert!(sorted < chain, "{sorted} {chain}");
}

/// Whether a plan's trimmed lines give an arm of a compound a tail of its own.
fn arm_tail(lines: &[String]) -> bool {
    (lines.windows(2)).any(|w| w[0].starts_with("arm ") && w[1].starts_with("limit"))
}

/// Section 11: a compound's tail carried into its arms. On `big` and `wide` (8,000 rows
/// each, indexes on `a` and on `b`), `ORDER BY k DESC LIMIT 3` over `UNION ALL`: each arm
/// given `ORDER BY` its item `DESC` and `LIMIT 3`, read backwards through its index, three
/// rows by id each, where with the plan off both tables are scanned whole; at the test's
/// factors and under the one-row budget, the arms' own fallbacks, the same rows. A key whose
/// item is a constant in an arm is left out of it; an arm whose every key is a constant gets
/// the window alone, its first rows in row id order. No tail: under a plain `UNION`, a key
/// that is no bare result column, a compound whose order reaches a value (in `FROM` of a
/// `SELECT DISTINCT`), under `EXISTS`, and with the section off.
#[test]
fn a_compounds_tail_carried_into_its_arms() {
    let (_c, _magoi, mut tx) = runs_tables("sql_in_order_arms");
    let chosen = Choices::default();
    let text = "SELECT a AS k FROM big UNION ALL SELECT b FROM wide ORDER BY k DESC LIMIT 3";
    assert_eq!(
        trimmed(&tx, text, &chosen),
        [
            "limit 3",
            "sort k DESC",
            "union all",
            "arm 1",
            "limit 3",
            "sort a DESC",
            "search big",
            "index big_a: all",
            "ids: reverse index order",
            "rows: a from the index",
            "output: k INTEGER = a",
            "arm 2",
            "limit 3",
            "sort b DESC",
            "search wide",
            "index wide_b: all",
            "ids: reverse index order",
            "rows: b from the index",
            "output: b INTEGER = b",
            "output: k INTEGER",
        ]
    );
    let (sorted, read) = rows_read(&mut tx, text, &none_on(), Factor::Measured, false);
    assert_eq!(read, (0, 16_000));
    // Three entries of each arm's index read alone (`docs/sql-new-reads-plan.md`, section 14),
    // no row read.
    note::entries();
    let (rows, read) = rows_read(&mut tx, text, &chosen, Factor::Measured, false);
    assert_eq!((rows, read, note::entries()), (sorted.clone(), (0, 0), 6));
    for (factor, one_row) in [(Factor::Fixed(0), true), (Factor::Fixed(u64::MAX), false)] {
        let (rows, _) = rows_read(&mut tx, text, &chosen, factor, one_row);
        assert_eq!(rows, sorted, "{factor:?} {one_row}");
    }
    // A key whose item is a constant in an arm is left out of it.
    let text = "SELECT 1 AS g, a AS k FROM big UNION ALL SELECT 2, b FROM wide \
                ORDER BY g, k LIMIT 3";
    let lines = trimmed(&tx, text, &chosen);
    assert_eq!(
        (lines.iter())
            .filter(|l| l.starts_with("sort "))
            .collect::<Vec<_>>(),
        ["sort g, k", "sort a", "sort b"],
        "{lines:#?}"
    );
    note::entries();
    let (rows, read) = rows_read(&mut tx, text, &chosen, Factor::Measured, false);
    let entries = note::entries();
    assert_eq!(
        rows,
        rows_read(&mut tx, text, &none_on(), Factor::Measured, false).0
    );
    assert_eq!((read, entries), ((0, 0), 6));
    // Every key a constant: the window alone, an arm's first rows in row id order.
    let text = "SELECT 1 AS g FROM big UNION ALL SELECT 2 FROM wide ORDER BY g LIMIT 3";
    let lines = trimmed(&tx, text, &chosen);
    assert!(arm_tail(&lines), "{lines:#?}");
    assert_eq!(
        lines.iter().filter(|l| l.starts_with("sort")).count(),
        1,
        "{lines:#?}"
    );
    let (rows, read) = rows_read(&mut tx, text, &chosen, Factor::Measured, false);
    assert_eq!(
        rows,
        rows_read(&mut tx, text, &none_on(), Factor::Measured, false).0
    );
    assert_eq!(read, (0, 6));
    // No tail.
    let off = Choices {
        in_order: Some(InOrder {
            arms: false,
            ..InOrder::ALL
        }),
        ..Choices::default()
    };
    let compound = "SELECT a AS k FROM big UNION ALL SELECT b FROM wide ORDER BY k LIMIT 3";
    for (text, choices) in [
        (
            "SELECT a AS k FROM big UNION SELECT b FROM wide ORDER BY k LIMIT 3".to_string(),
            &chosen,
        ),
        (
            "SELECT a AS k FROM big UNION ALL SELECT b FROM wide ORDER BY k + 1 LIMIT 3"
                .to_string(),
            &chosen,
        ),
        (format!("SELECT DISTINCT k FROM ({compound}) s"), &chosen),
        (
            format!("SELECT id FROM users WHERE EXISTS ({compound}) ORDER BY id LIMIT 2"),
            &chosen,
        ),
        (compound.to_string(), &off),
    ] {
        let lines = trimmed(&tx, &text, choices);
        assert!(!arm_tail(&lines), "{text}: {lines:#?}");
        let (rows, _) = rows_read(&mut tx, &text, choices, Factor::Measured, false);
        let (sorted, _) = rows_read(&mut tx, &text, &none_on(), Factor::Measured, false);
        assert_eq!(rows, sorted, "{text}");
    }
}

/// Section 12: a grouping read in its keys' order. On `big`, analysed (`a` in runs of 4),
/// `GROUP BY a LIMIT 3` reads `big_a` whole in its order: 3 groups of 4 rows a value and the
/// row that ends the third, 13 rows by id, where the map reads all 8,000; its budget 52 rows,
/// its fallback the index read whole, the scan. Not analysed, the groups are the guess,
/// weighed against the bar itself (`ON_A_GUESS_GROUPED`, gate 2): taken; with the heuristic
/// off a guess is never taken; with the margin off it is taken.
/// A `HAVING` and a range of the `WHERE` the read takes. An index with a column after the
/// keys that its ranges do not fix (`wide_c_b` under `GROUP BY c`) gives a group's rows out
/// of row id order: never read so. The groups read backwards: `ORDER BY a DESC`, every key
/// descending, dropped, the map's groups last to first. A group past the window never
/// ended: where the map fails on a `sum` outside `i64` in the second group, the read in order
/// gives the first (section 15's third exception). Each against the map, the section off.
#[test]
fn a_grouping_read_in_its_keys_order() {
    let (_c, _magoi, mut tx) = runs_tables("sql_in_order_groups");
    let chosen = Choices::default();
    let map = Choices {
        in_order: Some(InOrder {
            groups: false,
            ..InOrder::ALL
        }),
        ..Choices::default()
    };
    let forced = Choices {
        in_order: Some(InOrder {
            margin: false,
            ..InOrder::ALL
        }),
        ..Choices::default()
    };
    let text = "SELECT a, count(*), sum(b) FROM big GROUP BY a LIMIT 3";
    // Not analysed: the groups a guess, within the bar, taken; with the heuristic off,
    // turned away; with the margin off, taken.
    let guessing = |guesses: bool| Choices {
        in_order: Some(InOrder {
            guesses,
            ..InOrder::ALL
        }),
        ..Choices::default()
    };
    for (choices, taken) in [(&chosen, true), (&guessing(false), false), (&forced, true)] {
        let lines = trimmed(&tx, text, choices);
        assert_eq!(
            lines.contains(&"ids: index order".to_string()),
            taken,
            "{lines:#?}"
        );
    }
    run(&mut tx, "ANALYZE").unwrap();
    let (lines, _) = explained(&tx, text, &chosen);
    assert_eq!(
        lines,
        [
            "limit 3",
            "  group by a",
            "    aggregates: count(*), sum(b)",
            "    search big",
            "      index big_a: all",
            "      ids: index order",
            "      columns: a, b",
            "      gives up after: 52 rows, then:",
            "        scan big",
            "      estimate: 13 rows read (guessed), 3 kept, cost 857",
            "output: a INTEGER = a, \"count(*)\" INTEGER = count(*), \"sum(b)\" INTEGER = sum(b)",
        ]
    );
    let (mapped, read) = rows_read(&mut tx, text, &map, Factor::Measured, false);
    assert_eq!(read, (0, 8_000));
    let (rows, read) = rows_read(&mut tx, text, &chosen, Factor::Measured, false);
    assert_eq!((rows, read), (mapped.clone(), (13, 0)));
    for (factor, one_row) in [
        (Factor::Fixed(0), false),
        (Factor::Fixed(0), true),
        (Factor::Fixed(u64::MAX), false),
    ] {
        let (rows, _) = rows_read(&mut tx, text, &chosen, factor, one_row);
        assert_eq!(rows, mapped, "{factor:?} {one_row}");
    }
    // A `HAVING`, and a range of the `WHERE`, with an offset.
    for text in [
        "SELECT a, count(*) FROM big GROUP BY a HAVING sum(b) > 30 LIMIT 3",
        "SELECT a, max(b), id FROM big WHERE a > 10 GROUP BY a LIMIT 2 OFFSET 2",
    ] {
        let lines = trimmed(&tx, text, &chosen);
        assert!(
            lines.contains(&"ids: index order".to_string()),
            "{lines:#?}"
        );
        let (mapped, _) = rows_read(&mut tx, text, &map, Factor::Measured, false);
        for (factor, one_row) in [
            (Factor::Measured, false),
            (Factor::Fixed(0), true),
            (Factor::Fixed(u64::MAX), false),
        ] {
            let (rows, _) = rows_read(&mut tx, text, &chosen, factor, one_row);
            assert_eq!(rows, mapped, "{text}: {factor:?} {one_row}");
        }
    }
    // A column after the keys that the ranges do not fix: never in order.
    run(&mut tx, "CREATE INDEX wide_c_b ON wide (c, b)").unwrap();
    let text = "SELECT c, min(id), count(*) FROM wide GROUP BY c LIMIT 2";
    let lines = trimmed(&tx, text, &forced);
    assert!(
        !lines.contains(&"ids: index order".to_string()),
        "{lines:#?}"
    );
    // The groups read backwards.
    let text = "SELECT a, count(*), min(id) FROM big GROUP BY a ORDER BY a DESC LIMIT 3";
    let lines = trimmed(&tx, text, &chosen);
    assert!(
        lines.contains(&"group by a, last first".to_string())
            && !lines.iter().any(|l| l.starts_with("sort")),
        "{lines:#?}"
    );
    let (rows, _) = rows_read(&mut tx, text, &chosen, Factor::Measured, false);
    let off = Choices {
        in_order: Some(InOrder::NONE),
        ..Choices::default()
    };
    let lines = trimmed(&tx, text, &off);
    assert!(lines.contains(&"sort a DESC".to_string()), "{lines:#?}");
    assert_eq!(
        rows,
        rows_read(&mut tx, text, &off, Factor::Measured, false).0
    );
    // A group past the window never ended.
    for text in [
        "CREATE TABLE o (id INTEGER PRIMARY KEY, a INTEGER, v INTEGER)",
        "CREATE INDEX o_a ON o (a)",
        "INSERT INTO o VALUES (1, 1, 1), (2, 2, 9223372036854775807), (3, 2, 1), (4, 3, 5)",
    ] {
        run(&mut tx, text).unwrap();
    }
    let text = "SELECT a, sum(v) FROM o GROUP BY a LIMIT 1";
    let plan = plan_with(&tx, text, &map);
    assert!(exec::run_with(&mut tx, plan, Factor::Fixed(0)).is_err());
    let plan = plan_with(&tx, text, &forced);
    let rows = exec::run_with(&mut tx, plan, Factor::Fixed(0)).unwrap();
    assert_eq!(rows.rows(), [vec![Value::Integer(1), Value::Integer(1)]]);
    // The review's: a column after the key fixed only in another collation than its own
    // still orders a group's rows; the map.
    for text in [
        "CREATE TABLE p (id INTEGER PRIMARY KEY, b INTEGER, c TEXT)",
        "CREATE INDEX p_b_c ON p (b, c)",
        "INSERT INTO p VALUES (1, 1, 'x'), (2, 1, 'X'), (3, 2, 'X'), (4, 2, 'x'), (5, 3, 'x')",
    ] {
        run(&mut tx, text).unwrap();
    }
    let text = "SELECT b, min(id), id FROM p WHERE c = 'x' COLLATE nocase GROUP BY b LIMIT 2";
    let lines = trimmed(&tx, text, &forced);
    assert!(
        !lines.contains(&"ids: index order".to_string()),
        "{lines:#?}"
    );
    let (rows, _) = rows_read(&mut tx, text, &forced, Factor::Fixed(0), false);
    assert_eq!(
        rows,
        rows_read(&mut tx, text, &map, Factor::Fixed(0), false).0
    );
}

/// `got` against `want`, rows whose first column is their one sort key, by the rule of ties:
/// as many rows, the keys place by place, and every row of `want` whose key is not the last
/// key's, which can tie with a row past the window, among `got`.
fn tied(got: &[Vec<Value>], want: &[Vec<Value>], text: &str) {
    let keys = |rows: &[Vec<Value>]| rows.iter().map(|r| r[0].clone()).collect::<Vec<_>>();
    assert_eq!(keys(got), keys(want), "{text}");
    let last = want.last().map(|r| r[0].clone());
    for row in want {
        if Some(&row[0]) != last.as_ref() {
            assert!(got.contains(row), "{text}: {row:?} left out of {got:?}");
        }
    }
}

/// Section 13: stage 6's rule 14 lifted. On `p` (2,000 rows, an index on `a`) and `q` (1,000
/// rows, no index), each statement as chosen, with `InOrder::sorted_blocks` off (rule 14 as
/// it was: nothing made a join) and with `runs_expected` off; whether a subquery was made a
/// join, and the rows of the rule as it was. A block that sorts whatever is done, `ORDER BY
/// p.c`, no index of it: lifted outright, its `IN` made a join by the rule. An index that
/// holds the keys: the rule asked with the rows the read in order may read, `n`, four times
/// those expected, an `EXISTS` keeping a half by the guess and a run finding ten rows: at
/// `LIMIT 5`, `n` is 40, past twice ten, made a join; at `LIMIT 1`, 8, not; with the
/// heuristic off, the rule's first case (no index answers the correlation), both. A
/// conjunct that would be left holding a subquery (a captured value outside a correlating
/// equality, no candidate): none made, though the other is one the rule keeps. A select
/// item's subquery, asked with the window's rows (gate 2) and, with `InOrder::items_sorted`,
/// priced (`docs/sql-rule14-items-plan.md`, section 5), with the switch on and off: see
/// `items`' table; of a `SELECT DISTINCT`, which makes its items for every row, as any
/// block's: made. The rows are held by the rule of ties: the keys tie.
#[test]
fn rule_14_lifted() {
    use crate::sql::exec::note::Rule;
    let (c, engine, db) = setup_tables("sql_in_order_rule_14");
    let mut tx = db.begin().unwrap();
    let p: Vec<String> = (1..=2_000)
        .map(|i| format!("({i}, {}, {}, {})", i / 3, i % 7, i % 11))
        .collect();
    let q: Vec<String> = (1..=1_000)
        .map(|i| format!("({i}, {}, {})", i % 50, i * 2))
        .collect();
    for text in [
        "CREATE TABLE p (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, c INTEGER)".to_string(),
        "CREATE INDEX p_a ON p (a)".to_string(),
        format!("INSERT INTO p VALUES {}", p.join(", ")),
        "CREATE TABLE q (id INTEGER PRIMARY KEY, a INTEGER, c INTEGER)".to_string(),
        format!("INSERT INTO q VALUES {}", q.join(", ")),
        "CREATE TABLE r (id INTEGER PRIMARY KEY, a INTEGER, c INTEGER)".to_string(),
        "INSERT INTO r VALUES (1, 0, 1), (2, 1, 2), (3, 2, 3), (4, 3, 4), (5, 4, 5)".to_string(),
    ] {
        run(&mut tx, &text).unwrap();
    }
    let with = |in_order: InOrder| Choices {
        in_order: Some(in_order),
        ..Choices::default()
    };
    let rule_as_it_was = with(InOrder {
        sorted_blocks: false,
        ..InOrder::ALL
    });
    let unexpected = with(InOrder {
        runs_expected: false,
        ..InOrder::ALL
    });
    // Whether planning `text` under `choices` made a subquery a join.
    let made = |tx: &Tx<Sim>, text: &str, choices: &Choices| {
        note::rules();
        let plan = plan_with(tx, text, choices);
        check_text(&plan);
        let fired = note::rules();
        fired[Rule::SubSet as usize] + fired[Rule::SubAnti as usize] > 0
    };
    let sorts = "SELECT p.c, p.id FROM p WHERE p.id IN (SELECT q.c FROM q WHERE q.a = p.b) \
                 ORDER BY p.c LIMIT 5";
    let held = |limit: u64| {
        format!(
            "SELECT p.a, p.id FROM p WHERE EXISTS (SELECT 1 FROM q WHERE q.c = p.id) \
             ORDER BY p.a LIMIT {limit}"
        )
    };
    let left = "SELECT p.a, p.id FROM p WHERE EXISTS (SELECT 1 FROM q WHERE q.c = p.id) \
                AND EXISTS (SELECT 1 FROM q q2 WHERE q2.c = p.id AND q2.a > p.b) \
                ORDER BY p.a LIMIT 5";
    for (text, default, without) in [
        (sorts.to_string(), true, true),
        (held(5), true, true),
        (held(1), false, true),
        (left.to_string(), false, false),
    ] {
        assert_eq!(made(&tx, &text, &Choices::default()), default, "{text}");
        assert_eq!(made(&tx, &text, &unexpected), without, "{text}: unexpected");
        assert!(
            !made(&tx, &text, &rule_as_it_was),
            "{text}: the rule as it was"
        );
        let (rows, _) = rows_read(&mut tx, &text, &Choices::default(), Factor::Measured, false);
        let (want, _) = rows_read(&mut tx, &text, &rule_as_it_was, Factor::Measured, false);
        tied(&rows, &want, &text);
    }
    // A select item's subquery, by the window, priced with the switch on.
    let grouped = |tx: &Tx<Sim>, text: &str, choices: &Choices| {
        note::rules();
        let plan = plan_with(tx, text, choices);
        check_text(&plan);
        note::rules()[Rule::SubGrouped as usize] > 0
    };
    let items_off = with(InOrder {
        items_sorted: false,
        ..InOrder::ALL
    });
    // With the set not keyed, the switch does not stand: an unkeyed set is tried row by row
    // (the review's), so each item is made as with the switch off.
    let keys_off = Choices {
        new_reads: Some(NewReads {
            keyed: false,
            ..NewReads::ALL
        }),
        ..Choices::default()
    };
    let item = |keys: &str, limit: u64| {
        format!(
            "SELECT p.{keys}, p.id, (SELECT max(q.c) FROM q WHERE q.a = p.b) FROM p \
             ORDER BY p.{keys} LIMIT {limit}"
        )
    };
    // A `SELECT DISTINCT` makes its items for every row: asked as any block's, made.
    let distinct = "SELECT DISTINCT p.c, p.b, (SELECT max(q.c) FROM q WHERE q.a = p.b) \
                    FROM p ORDER BY p.c DESC LIMIT 5"
        .to_string();
    // A grouping block sorts whatever is done (sorted by its aggregate: sorted by its key, the
    // proofs drop the sort): its item never made, the switch on or off.
    let grouping = "SELECT count(*), p.c, (SELECT max(q.c) FROM q WHERE q.a = p.c) FROM p \
                    GROUP BY p.c ORDER BY count(*) DESC, p.c LIMIT 10"
        .to_string();
    // Against `r`, of 5 rows: the price refuses it, a candidate all the same.
    let short = "SELECT p.c, p.id, (SELECT max(r.c) FROM r WHERE r.a = p.b) FROM p \
                 ORDER BY p.c LIMIT 5"
        .to_string();
    let always = Choices {
        weigh: Some(Weigh::Always),
        ..Choices::default()
    };
    assert!(grouped(&tx, &short, &always), "{short}: a candidate");
    // `items`: each statement, whether its item is made as chosen and with `items_sorted`
    // off. The price, `4 C + KEY S L + HOLD S + K (KEY L + TRY) <= W R`, worked by hand from
    // the estimates: `q`'s set of 1,000 rows read (`C`), 100 held by the guess (`S`, `L` 6.64),
    // a run a scan of `q` (`R` 1,000). Where `p` is sorted (keys `c`, no index), `K` is its
    // 2,000 rows: 4,000 + 66 + 25 + 2,000 x 0.964 = 6,020, past `W R` at 6 rows (6,000) and
    // within it at 7. Where `p_a` holds the keys within the budget (2,000 / 64 is 31 rows), `K`
    // is the rows the read in order may read, 4 times the window: at 2 and 4 rows, 4,099 and
    // 4,107, past 2,000 and 4,000 (gate 2's rule made both); at 5, 4,111 within 5,000; at 40,
    // past the budget, 6,020 within 40,000. Against `r`: `C` and `R` 5, `S` one row (`L` 0),
    // `K` 2,000: 20 + 0.25 + 600 = 620, past `W R` = 25.
    let items = [
        (item("c", 6), false, false),
        (item("c", 7), true, false),
        (item("a", 1), false, false),
        (item("a", 2), false, true),
        (item("a", 4), false, true),
        (item("a", 5), true, true),
        (item("a", 40), true, false),
        (distinct, true, true),
        (grouping, false, false),
        (short, false, false),
    ];
    // A set its price refuses undone with the block as it was (`CHECK_UNDO` asserts it).
    use crate::sql::plan::sub::{CHECK_UNDO, HELD_BYTES};
    for (text, made, off) in items {
        CHECK_UNDO.set(true);
        let as_chosen = grouped(&tx, &text, &Choices::default());
        CHECK_UNDO.set(false);
        assert_eq!(as_chosen, made, "{text}");
        assert_eq!(
            grouped(&tx, &text, &items_off),
            off,
            "{text}: items_sorted off"
        );
        assert_eq!(grouped(&tx, &text, &keys_off), off, "{text}: keys off");
        let (rows, _) = rows_read(&mut tx, &text, &Choices::default(), Factor::Measured, false);
        let (want, _) = rows_read(&mut tx, &text, &rule_as_it_was, Factor::Measured, false);
        tied(&rows, &want, &text);
    }
    // Where nothing is estimated (an order and reads given, no lengths), nothing is priced
    // and no length read: the rule as asked, with the window's count, not its end (`LIMIT 1
    // OFFSET 50` is fewer than `SET_MAKING`). The set keyed, as the switch needs (given
    // reads take `NewReads::NONE`).
    let unestimated = Choices {
        order: LoopOrder::Written,
        reads: Reads::Lookups,
        in_order: Some(InOrder::ALL),
        new_reads: Some(NewReads::ALL),
        weigh: Some(Weigh::Rule),
        ..Choices::default()
    };
    let offset = |limit: u64| {
        format!(
            "SELECT p.c, p.id, (SELECT max(q.c) FROM q WHERE q.a = p.b) FROM p \
             ORDER BY p.c LIMIT {limit} OFFSET 50"
        )
    };
    assert!(!grouped(&tx, &offset(1), &unestimated), "{}", offset(1));
    assert!(grouped(&tx, &offset(2), &unestimated), "{}", offset(2));
    // Two candidates the rule keeps, the bound on a held table set at 150 rows, between the
    // sets' estimates (100 rows of `q`'s values and 200 of `p`'s, by the guess): the second
    // past it, both undone, the block as it was (`CHECK_UNDO` asserts it), the rows the rule's
    // as it was. With a select item's subquery beside them, the conjuncts are weighed first
    // and undone with the block as it was, and the item is not made a join after them: the
    // block keeps its conjuncts' subqueries (section 13).
    let two = "SELECT p.a, p.id FROM p WHERE EXISTS (SELECT 1 FROM q WHERE q.c = p.id) \
               AND EXISTS (SELECT 1 FROM p p2 WHERE p2.c = p.id) ORDER BY p.a LIMIT 5";
    let item = "SELECT p.a, p.id, (SELECT max(q.c) FROM q WHERE q.a = p.b) FROM p \
                WHERE EXISTS (SELECT 1 FROM q WHERE q.c = p.id) \
                AND EXISTS (SELECT 1 FROM p p2 WHERE p2.c = p.id) ORDER BY p.a LIMIT 5";
    assert!(made(&tx, two, &Choices::default()), "{two}");
    for text in [two, item] {
        CHECK_UNDO.set(true);
        HELD_BYTES.set(Some(150 * crate::sql::plan::choose::ROW_BYTES));
        let undone = !made(&tx, text, &Choices::default());
        let grouped = note::rules()[Rule::SubGrouped as usize];
        let plan = plan_with(&tx, text, &Choices::default());
        let fired = note::rules()[Rule::SubGrouped as usize];
        let (rows, _) = rows_read(&mut tx, text, &Choices::default(), Factor::Measured, false);
        HELD_BYTES.set(None);
        CHECK_UNDO.set(false);
        drop(plan);
        assert!(undone, "{text}: both undone");
        assert_eq!((grouped, fired), (0, 0), "{text}: the item");
        let (want, _) = rows_read(&mut tx, text, &rule_as_it_was, Factor::Measured, false);
        tied(&rows, &want, text);
    }
    drop((c, engine));
}

/// Section 7: a chain of two links. `cc`'s `code` a key (NOT NULL, unique), then `oo` looked up
/// through `(user_id, id)`, `user_id` fixed by the outer row, holding `o.id`, a key of `oo`,
/// then `ii` looked up through `(order_id, n)` holding `i.n`: `ORDER BY c.code, o.id, i.n
/// LIMIT 5` reads one customer, three orders and four items by id, eight in all; the sort's
/// rows at the test's factors and under the one-row budget.
#[test]
fn a_chain_of_two_links() {
    let (_c, _magoi, db) = setup_tables("sql_in_order_two_links");
    let mut tx = db.begin().unwrap();
    let c: Vec<String> = (1..=50)
        .map(|i| format!("({i}, {})", (i * 37) % 53))
        .collect();
    let o: Vec<String> = (1..=500)
        .map(|i| format!("({i}, {}, {})", i % 50 + 1, i % 9))
        .collect();
    let it: Vec<String> = (1..=2_000)
        .map(|i| format!("({i}, {}, {})", i % 500 + 1, (i * 7) % 13))
        .collect();
    for text in [
        "CREATE TABLE cc (id INTEGER PRIMARY KEY, code INTEGER NOT NULL)".to_string(),
        "CREATE UNIQUE INDEX cc_code ON cc (code)".to_string(),
        format!("INSERT INTO cc VALUES {}", c.join(", ")),
        "CREATE TABLE oo (id INTEGER PRIMARY KEY, user_id INTEGER, at INTEGER)".to_string(),
        "CREATE INDEX oo_user ON oo (user_id, id)".to_string(),
        format!("INSERT INTO oo VALUES {}", o.join(", ")),
        "CREATE TABLE ii (id INTEGER PRIMARY KEY, order_id INTEGER, n INTEGER)".to_string(),
        "CREATE INDEX ii_order ON ii (order_id, n)".to_string(),
        format!("INSERT INTO ii VALUES {}", it.join(", ")),
    ] {
        run(&mut tx, &text).unwrap();
    }
    let text = "SELECT c.code, o.id, i.n FROM cc c JOIN oo o ON o.user_id = c.id \
                JOIN ii i ON i.order_id = o.id ORDER BY c.code, o.id, i.n LIMIT 5";
    keyed_sorted(&tx, text, "keyed by: ");
    let lines = trimmed(&tx, text, &unkeyed());
    let links: Vec<&str> = (lines.windows(2))
        .filter(|w| w[1] == "ids: index order")
        .map(|w| w[0].as_str())
        .collect();
    assert_eq!(
        links,
        [
            "index cc_code: all",
            "index oo_user, for each outer row: user_id = c.id",
            "index ii_order, for each outer row: order_id = o.id",
        ],
        "{lines:#?}"
    );
    let (sorted, _) = rows_read(&mut tx, text, &none_on(), Factor::Measured, false);
    let (rows, read) = rows_read(&mut tx, text, &unkeyed(), Factor::Measured, false);
    assert_eq!((rows, read), (sorted.clone(), (8, 0)));
    for (factor, one_row) in [(Factor::Fixed(0), true), (Factor::Fixed(u64::MAX), false)] {
        let (rows, _) = rows_read(&mut tx, text, &unkeyed(), factor, one_row);
        assert_eq!(rows, sorted, "{factor:?} {one_row}");
    }
}

/// Section 12's wider margin: `GROUP BY a, b` through an index on `(a, b)`, on `big` not
/// analysed. The groups are the guess's product of the two keys' values, more than the rows
/// kept, so a group is a row, the read in order a few rows by id: within `ON_A_GUESS` of the
/// scan, taken; with the heuristic off a guessed count is never taken. The map's rows.
#[test]
fn a_grouping_of_two_keys_on_a_guess() {
    let (_c, _magoi, mut tx) = runs_tables("sql_in_order_two_keys");
    run(&mut tx, "CREATE INDEX big_a_b ON big (a, b)").unwrap();
    let text = "SELECT a, b, count(*) FROM big GROUP BY a, b LIMIT 3";
    let lines = trimmed(&tx, text, &Choices::default());
    assert!(
        lines.contains(&"index big_a_b: all".to_string()),
        "{lines:#?}"
    );
    let off = Choices {
        in_order: Some(InOrder {
            guesses: false,
            ..InOrder::ALL
        }),
        ..Choices::default()
    };
    let lines = trimmed(&tx, text, &off);
    assert!(
        !lines.contains(&"ids: index order".to_string()),
        "{lines:#?}"
    );
    let map = Choices {
        in_order: Some(InOrder {
            groups: false,
            ..InOrder::ALL
        }),
        ..Choices::default()
    };
    let (mapped, _) = rows_read(&mut tx, text, &map, Factor::Measured, false);
    for (factor, one_row) in [(Factor::Measured, false), (Factor::Fixed(0), true)] {
        let (rows, _) = rows_read(&mut tx, text, &Choices::default(), factor, one_row);
        assert_eq!(rows, mapped, "{factor:?} {one_row}");
    }
}

/// Section 6's second fallback past `SAME_LOOPS_TIMES`: a join whose conjunct holds a
/// subquery, `ORDER BY o.at DESC LIMIT 3` through `orders_at`. Under the cut the read in
/// order costs some 1,300, well within the bar, the cheapest loops sorted at some 77,000;
/// but its fallback is the same loops, sorted, which read whole cost past two bars: so it is
/// turned away, and the loops sorted. With the margin off it is taken, and gives the sort's
/// rows at the test's factors and under the one-row budget.
#[test]
fn the_same_loops_past_their_times() {
    let (_c, _magoi, mut tx) = shop("sql_in_order_same_past");
    let text = "SELECT u.name, o.at FROM users u JOIN orders o ON o.user_id = u.id \
                WHERE (SELECT count(*) FROM users v WHERE v.id = u.id AND v.age = u.age) > 0 \
                ORDER BY o.at DESC LIMIT 3";
    let lines = trimmed(&tx, text, &unkeyed());
    assert!(
        !lines.iter().any(|l| l.starts_with("gives up after")),
        "{lines:#?}"
    );
    // With lookups kept by their values (`docs/sql-new-reads-plan.md`, section 6), kept only
    // on values analysed (its gate 1), turned away as well.
    let kept = trimmed(&tx, text, &Choices::default());
    assert!(
        !kept.iter().any(|l| l.starts_with("gives up after")),
        "{kept:#?}"
    );
    let forced = Choices {
        in_order: Some(InOrder {
            margin: false,
            ..InOrder::ALL
        }),
        ..unkeyed()
    };
    let lines = trimmed(&tx, text, &forced);
    assert!(
        lines.iter().any(|l| l == "the same loops, sorted"),
        "{lines:#?}"
    );
    let (sorted, _) = rows_read(&mut tx, text, &none_on(), Factor::Measured, false);
    for (choices, factor, one_row) in [
        (&Choices::default(), Factor::Measured, false),
        (&unkeyed(), Factor::Measured, false),
        (&forced, Factor::Measured, false),
        (&forced, Factor::Fixed(0), true),
        (&forced, Factor::Fixed(u64::MAX), false),
    ] {
        let (rows, _) = rows_read(&mut tx, text, choices, factor, one_row);
        assert_eq!(rows, sorted, "{factor:?} {one_row}");
    }
}

/// Section 7, the review's: a link is an index that finishes the keys or holds a key of its
/// table. `oo_user_at` on `(user_id, at)`, made first, holds `o.at` and no key of `oo`;
/// `oo_user_at_id` after it holds `o.at, o.id`, the rest: the chain passes over the first
/// and takes the second, and gives the sort's rows.
#[test]
fn a_chain_passes_over_a_link_that_ends_it() {
    let (_c, _magoi, db) = setup_tables("sql_in_order_link_ends");
    let mut tx = db.begin().unwrap();
    let c: Vec<String> = (1..=50)
        .map(|i| format!("({i}, {})", (i * 37) % 53))
        .collect();
    let o: Vec<String> = (1..=500)
        .map(|i| format!("({i}, {}, {})", i % 50 + 1, i % 9))
        .collect();
    for text in [
        "CREATE TABLE cc (id INTEGER PRIMARY KEY, code INTEGER NOT NULL)".to_string(),
        "CREATE UNIQUE INDEX cc_code ON cc (code)".to_string(),
        format!("INSERT INTO cc VALUES {}", c.join(", ")),
        "CREATE TABLE oo (id INTEGER PRIMARY KEY, user_id INTEGER, at INTEGER)".to_string(),
        "CREATE INDEX oo_user_at ON oo (user_id, at)".to_string(),
        "CREATE INDEX oo_user_at_id ON oo (user_id, at, id)".to_string(),
        format!("INSERT INTO oo VALUES {}", o.join(", ")),
    ] {
        run(&mut tx, &text).unwrap();
    }
    let text = "SELECT c.code, o.at, o.id FROM cc c JOIN oo o ON o.user_id = c.id \
                ORDER BY c.code, o.at, o.id LIMIT 5";
    keyed_sorted(&tx, text, "keyed by: o.user_id = c.id");
    let lines = trimmed(&tx, text, &unkeyed());
    assert!(
        (lines.windows(2)).any(|w| w[0]
            == "index oo_user_at_id, for each outer row: user_id = c.id"
            && w[1] == "ids: index order"),
        "{lines:#?}"
    );
    let (sorted, _) = rows_read(&mut tx, text, &none_on(), Factor::Measured, false);
    for (factor, one_row) in [
        (Factor::Measured, false),
        (Factor::Fixed(0), true),
        (Factor::Fixed(u64::MAX), false),
    ] {
        let (rows, _) = rows_read(&mut tx, text, &unkeyed(), factor, one_row);
        assert_eq!(rows, sorted, "{factor:?} {one_row}");
    }
}

/// The choices the default gives, no held table keyed and no lookup kept
/// (`docs/sql-new-reads-plan.md`, sections 4 and 6): the reads a test was written for where a
/// keyed hold or a kept lookup of the loops sorted beats them on these short tables since that
/// plan's steps 2 and 4, which the test pins with them off (the user's decisions, 1 December
/// 2026), and checks the new plan taken with them on.
fn unkeyed() -> Choices {
    Choices {
        new_reads: Some(NewReads {
            keyed: false,
            kept: false,
            ..NewReads::ALL
        }),
        ..Choices::default()
    }
}

/// The choices the default gives, no held table keyed: lookups kept.
fn unkeyed_kept() -> Choices {
    Choices {
        new_reads: Some(NewReads {
            keyed: false,
            ..NewReads::ALL
        }),
        ..Choices::default()
    }
}

/// Asserts that `text`'s plan with the default choices is loops sorted, a table held and
/// keyed by a key that `key` begins.
#[track_caller]
fn keyed_sorted(tx: &Tx<Sim>, text: &str, key: &str) {
    let lines = trimmed(tx, text, &Choices::default());
    assert!(
        lines.iter().any(|l| l.starts_with(key))
            && !lines.iter().any(|l| l.starts_with("gives up")),
        "{lines:#?}"
    );
}

/// Section 15, the review's: groups read backwards fail as the sort fails. `GROUP BY a ORDER
/// BY a DESC` on `big`, four rows a group, a `HAVING` (on an aggregate, so that it stays one)
/// that fails in two groups, `a = 1` by a division by zero and `a = 3` by an overflow: the
/// map's order meets `a = 1` first, last first or not; and so do the groups read by hops
/// backwards (`docs/sql-new-reads-plan.md`, section 10), the default's plan since step 8, and
/// the groups read in their keys' order, with the hops off.
#[test]
fn groups_read_backwards_fail_as_sorted() {
    let (_c, _magoi, mut tx) = runs_tables("sql_in_order_backward_fails");
    let text = "SELECT a, count(*) FROM big GROUP BY a HAVING count(*) / (a - 1) >= -10 \
                AND 9223372036854775807 + count(*) / (abs(a - 3) + 4) > 0 ORDER BY a DESC";
    let sorted = Choices {
        in_order: Some(InOrder {
            groups: false,
            ..InOrder::ALL
        }),
        ..Choices::default()
    };
    let no_hops = Choices {
        new_reads: Some(NewReads {
            hops: false,
            ..NewReads::ALL
        }),
        ..Choices::default()
    };
    for (choices, hops) in [(Choices::default(), true), (no_hops.clone(), false)] {
        let lines = trimmed(&tx, text, &choices);
        assert!(
            lines.iter().any(|l| l.starts_with("group by a, last first")
                && l.contains(", by hops of index ") == hops),
            "{text}: {lines:#?}"
        );
    }
    let failed = |tx: &mut Tx<Sim>, choices: &Choices| {
        let plan = plan_with(tx, text, choices);
        let got = exec::run_with(tx, plan, Factor::Measured).map(|r| r.rows().to_vec());
        format!("{:?}", got.expect_err("the HAVING fails"))
    };
    let want = failed(&mut tx, &sorted);
    assert!(want.contains("division by zero"), "{want}");
    assert_eq!(failed(&mut tx, &Choices::default()), want);
    assert_eq!(failed(&mut tx, &no_hops), want);
}

/// Section 15, the review's: a grouping read in its keys' order stops at the first row of the
/// group past the window, its aggregates' arguments not evaluated. `GROUP BY a LIMIT 1` on
/// `big`: `a = 0` is ids 1 to 4, `c` 1 to 4, `sum(10 / c)` 20; the first row of `a = 1`, id 5,
/// has `c = 0`, which the map, reading every row, fails on. And the review's fallback of an
/// index read whole: past the one-row budget, the scan of `big`'s 8,000 rows, not its ids
/// sorted and read by id, `EXPLAIN` writing `scan big`; the map's rows.
#[test]
fn a_grouping_in_order_stops_before_the_next_groups_arguments() {
    let (_c, _magoi, mut tx) = runs_tables("sql_in_order_group_stops");
    let text = "SELECT a, sum(10 / c) FROM big GROUP BY a LIMIT 1";
    // Stage 7's read: the groups by hops (`docs/sql-new-reads-plan.md`, section 10) off, which
    // would read the three groups' points and no row past them, and the index read alone
    // (section 14) off, so that the fallback's rows are read by id.
    let forced = Choices {
        in_order: Some(InOrder {
            margin: false,
            ..InOrder::ALL
        }),
        new_reads: Some(NewReads {
            hops: false,
            alone: false,
            ..NewReads::ALL
        }),
        ..Choices::default()
    };
    let lines = trimmed(&tx, text, &forced);
    assert!(
        lines.contains(&"ids: index order".to_string()),
        "{lines:#?}"
    );
    let (rows, _) = rows_read(&mut tx, text, &forced, Factor::Measured, false);
    assert_eq!(rows, [[Value::Integer(0), Value::Integer(20)]]);
    let plan = plan_with(&tx, text, &none_on());
    let mapped = exec::run_with(&mut tx, plan, Factor::Measured).map(|r| r.rows().to_vec());
    assert!(
        format!("{mapped:?}").contains("division by zero"),
        "{mapped:?}"
    );
    let text = "SELECT a, count(*) FROM big GROUP BY a LIMIT 3";
    let lines = trimmed(&tx, text, &forced);
    let at = (lines.iter()).position(|l| l.starts_with("gives up after:"));
    assert_eq!(
        at.map(|k| lines[k + 1].as_str()),
        Some("scan big"),
        "{lines:#?}"
    );
    let (rows, read) = rows_read(&mut tx, text, &forced, Factor::Fixed(0), true);
    assert_eq!(read, (1, 8_000));
    let (want, _) = rows_read(&mut tx, text, &none_on(), Factor::Measured, false);
    assert_eq!(rows, want);
}

/// Sections 8 to 10 and 12 on runs of each kind: `rr`, 240 rows, `a` NULL for the first six ids
/// and then in runs of four, `n` a TEXT in `nocase` of runs of eight spelled two ways, `c` the id
/// modulo 5, so in runs of 48, longer than any window; `k` the id modulo 2. Every read is taken,
/// nothing weighed, and gives the sort's rows whether it reads to its window's end, gives up
/// before its first row, or gives up part of the way with runs finished and rows taken, and
/// carries on.
#[test]
fn runs_of_each_kind_and_a_made_read_carry_on() {
    let (_c, _magoi, db) = setup_tables("sql_in_order_each_run");
    let mut tx = db.begin().unwrap();
    let rows: Vec<String> = (1..=240)
        .map(|i: i64| {
            let a = match i {
                1..=6 => "NULL".to_string(),
                _ => ((i + 1) / 4).to_string(),
            };
            let letter = char::from(b'a' + u8::try_from((i - 1) / 8 % 26).unwrap());
            let n = match i % 2 {
                0 => format!("{letter}{}", (i - 1) / 8),
                _ => format!("{}{}", letter.to_ascii_uppercase(), (i - 1) / 8),
            };
            format!("({i}, {a}, {}, {}, '{n}', {})", i * 7 % 241, i % 5, i % 2)
        })
        .collect();
    for text in [
        "CREATE TABLE rr (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, c INTEGER, \
         n TEXT COLLATE nocase, k INTEGER)",
        "CREATE INDEX rr_a ON rr (a)",
        "CREATE INDEX rr_c ON rr (c)",
        "CREATE INDEX rr_n ON rr (n)",
        "CREATE INDEX rr_kb ON rr (k, b)",
        "CREATE TABLE one (x INTEGER)",
        "INSERT INTO one VALUES (1)",
        &format!("INSERT INTO rr VALUES {}", rows.join(", ")),
    ] {
        run(&mut tx, text).unwrap_or_else(|e| panic!("{text}: {e:?}"));
    }
    let forced = |carried: bool| Choices {
        in_order: Some(InOrder {
            carried,
            margin: false,
            ..InOrder::ALL
        }),
        ..Choices::default()
    };
    let first_of_two = "in order: the first 1 of 2 keys";
    let mut fewer = Vec::new();
    for (text, line) in [
        (
            "SELECT id, a, b FROM rr ORDER BY a, b LIMIT 6 OFFSET 2",
            first_of_two,
        ),
        (
            "SELECT id, a, b FROM rr ORDER BY a DESC, b LIMIT 7",
            first_of_two,
        ),
        (
            "SELECT id, n, b FROM rr WHERE c <> 1 ORDER BY n, b LIMIT 8 OFFSET 1",
            first_of_two,
        ),
        (
            "SELECT id, n, b FROM rr WHERE c = 1 ORDER BY n DESC, b LIMIT 5 OFFSET 1",
            first_of_two,
        ),
        (
            "SELECT id, c, b FROM rr ORDER BY c DESC, b LIMIT 3",
            first_of_two,
        ),
        (
            "SELECT id, a, b FROM rr WHERE c = 1 ORDER BY a, b LIMIT 5 OFFSET 1",
            first_of_two,
        ),
        // A made read: 120 rows of `k = 1` in `b`'s order, one in five kept.
        (
            "SELECT id, b FROM rr WHERE k = (SELECT x FROM one) AND mod(id, 5) = 1 ORDER BY b \
             LIMIT 2 OFFSET 1",
            "ids: index order",
        ),
        (
            "SELECT id, b FROM rr WHERE k = (SELECT x FROM one) AND mod(id, 5) = 1 ORDER BY b DESC \
             LIMIT 3 OFFSET 2",
            "ids: reverse index order",
        ),
    ] {
        let plan = trimmed(&tx, text, &forced(true));
        assert!(plan.iter().any(|l| l == line), "{text}: {plan:#?}");
        let (want, _) = rows_read(&mut tx, text, &none_on(), Factor::Measured, false);
        for (factor, one_row) in [
            (Factor::Fixed(0), false),
            (Factor::Fixed(0), true),
            // Given up after 23, 15 and 11 rows.
            (Factor::Fixed(10), false),
            (Factor::Fixed(15), false),
            (Factor::Fixed(20), false),
            (Factor::Fixed(u64::MAX), false),
        ] {
            let [on, off] = [true, false].map(|carried| {
                let (rows, read) = rows_read(&mut tx, text, &forced(carried), factor, one_row);
                assert_eq!(
                    rows, want,
                    "{text} {factor:?} {one_row}, carried on {carried}"
                );
                read.0 + read.1
            });
            assert!(on <= off, "{text} {factor:?} {one_row}: {on} {off}");
            if on < off {
                fewer.push(text);
            }
        }
    }
    // Carried on, the fallback passes over the rows done with: fewer are read where those stand
    // at an end of what it walks, as one index's finished runs and both made reads' rows do.
    fewer.dedup();
    assert_eq!(fewer.len(), 3, "{fewer:#?}");
    // A grouping read in its keys' order, a constant among them and a NULL group first.
    let groups = Choices {
        new_reads: Some(NewReads {
            hops: false,
            ..NewReads::ALL
        }),
        ..forced(true)
    };
    for text in [
        "SELECT a, count(*), sum(b) FROM rr GROUP BY a LIMIT 3",
        "SELECT a, count(*), sum(b) FROM rr WHERE c < 4 GROUP BY a HAVING count(*) > 2 LIMIT 4",
        "SELECT n, count(*), sum(b) FROM rr GROUP BY n LIMIT 2 OFFSET 1",
        "SELECT a, count(*), sum(b) FROM rr GROUP BY 'x', a LIMIT 3",
    ] {
        let plan = trimmed(&tx, text, &groups);
        assert!(
            plan.iter().any(|l| l == "ids: index order"),
            "{text}: {plan:#?}"
        );
        let (want, _) = rows_read(&mut tx, text, &none_on(), Factor::Measured, false);
        for factor in [0, 10, 15, 20, u64::MAX] {
            let (rows, _) = rows_read(&mut tx, text, &groups, Factor::Fixed(factor), false);
            assert_eq!(rows, want, "{text} {factor}");
        }
    }
    let text = "SELECT a, count(*) FROM rr GROUP BY 'x', a LIMIT 1";
    let (rows, _) = rows_read(&mut tx, text, &groups, Factor::Fixed(0), false);
    assert_eq!(rows, [[Value::Null, Value::Integer(6)]]);
}

/// Sections 4 to 7's layouts and fallbacks, each deterministic: a first table read across a
/// `LEFT` join it is written after (`Layout::crossed`); a `RIGHT` join's table, read first by its
/// segment; a `CROSS JOIN` that keeps a chain's first table after the other, so that there is no
/// chain, and, the other way round, one; and a fallback that is the same loops, sorted, where a
/// conjunct is past `MERGE_NODES` or `MERGE_HEIGHT`, which no second list copies. The rows are
/// the sort's at each budget.
#[test]
fn ordered_joins_by_their_layouts() {
    let (_c, _magoi, mut tx) = customers("sql_in_order_layouts");
    let forced = Choices {
        in_order: Some(InOrder {
            margin: false,
            ..InOrder::ALL
        }),
        ..unkeyed()
    };
    let join = "SELECT u.id, o.at FROM users u JOIN orders o ON o.user_id = u.id";
    let list: Vec<String> = (0..1_100).map(|i| i.to_string()).collect();
    let wide = format!(
        "{join} WHERE o.total IN ({}) ORDER BY o.at DESC LIMIT 3",
        list.join(", ")
    );
    let ones = " + 1".repeat(80);
    let tall = format!(
        "SELECT u.id{ones} AS k, o.at FROM users u JOIN orders o ON o.user_id = u.id \
         WHERE k{ones} > o.total - 200 ORDER BY o.at DESC LIMIT 3"
    );
    let same = "the same loops, sorted";
    for (text, has, lacks) in [
        (
            "SELECT u.id, v.name, o.at FROM users u LEFT JOIN users v ON v.name = u.name \
             AND v.id > u.id JOIN orders o ON o.user_id = u.id ORDER BY o.at LIMIT 3",
            "index orders_at: all",
            Some(same),
        ),
        (
            "SELECT u.id, o.at FROM users u RIGHT JOIN orders o ON o.user_id = u.id \
             AND u.id > 100 ORDER BY o.at LIMIT 3",
            "index orders_at: all",
            Some(same),
        ),
        (
            "SELECT c.code, o.at FROM customers c CROSS JOIN orders o WHERE o.user_id = c.id \
             ORDER BY c.code, o.at LIMIT 5",
            "index customers_code: all",
            Some(same),
        ),
        (
            "SELECT c.code, o.at FROM orders o CROSS JOIN customers c WHERE o.user_id = c.id \
             ORDER BY c.code, o.at LIMIT 5",
            "sort c.code, o.at",
            Some("gives up after"),
        ),
        (
            &format!("{join} ORDER BY o.at DESC LIMIT 3"),
            "ids: reverse index order",
            Some(same),
        ),
        (&wide, same, None),
        (&tall, same, None),
    ] {
        let got = trimmed(&tx, text, &forced);
        assert!(got.iter().any(|l| l == has), "{text}\nno {has}: {got:#?}");
        assert!(
            !(got.iter()).any(|l| lacks.is_some_and(|lacks| l.contains(lacks))),
            "{text}\na {lacks:?}: {got:#?}"
        );
        // `customers` in its order, and `orders` in its own for each: a chain.
        assert_eq!(
            a_link(&got),
            has == "index customers_code: all",
            "{text}: {got:#?}"
        );
        // Read across the `LEFT` join: `orders`, written after it, before its fill.
        if text.contains("LEFT JOIN") {
            let at = |line: &str| got.iter().rposition(|l| l == line).unwrap();
            assert!(at(has) < at("fill with NULLs"), "{text}: {got:#?}");
            assert!(at(has) < at("lookup users AS u"), "{text}: {got:#?}");
        }
        let (want, _) = rows_read(&mut tx, text, &none_on(), Factor::Measured, false);
        assert!(!want.is_empty(), "{text}");
        for (factor, one_row) in [
            (Factor::Measured, false),
            (Factor::Fixed(0), true),
            (Factor::Fixed(0), false),
            (Factor::Fixed(u64::MAX), false),
        ] {
            let (rows, _) = rows_read(&mut tx, text, &forced, factor, one_row);
            assert_eq!(rows, want, "{text} {factor:?} {one_row}");
        }
    }
}
