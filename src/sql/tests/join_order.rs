//! The order of the loops and the reads chosen (`docs/sql-joins-plan.md`, sections 6 and
//! 10): the runs and the groups of each written form; `CROSS JOIN` holding its table
//! after those before it; no table crossing an outer join; the estimate, given lengths,
//! on the opening's query and others; the share of each form; and the lengths a plan
//! reads.

use super::support::{Sim, plan_with, run, setup_tables};
use crate::model::tables::{Tx, Value};
use crate::sql::exec::note;
use crate::sql::expr::Bound;
use crate::sql::plan::choose::{EXACT_TABLES, share_of};
use crate::sql::plan::join::{Group, Joined, Layout, Segment};
use crate::sql::plan::query::flat;
use crate::sql::plan::{Choices, InOrder, LoopOrder, Node, Reading, Reads, Rewrites, Source};

/// How the sources of `text` are joined, in the order written.
fn joined(text: &str) -> Vec<Joined> {
    let sqlparse::ast::Statement::Query(query) = sqlparse::parse(text).unwrap() else {
        panic!("not a query: {text}");
    };
    flat(&query.select)
        .into_iter()
        .map(|(_, j, _)| j.unwrap())
        .collect()
}

/// The choices of the estimate under the lengths given.
fn chosen(lengths: &[u64]) -> Choices {
    Choices {
        order: LoopOrder::Chosen,
        reads: Reads::Chosen,
        lengths: Some(lengths.to_vec()),
        ..Default::default()
    }
}

/// The estimate's cost of the loops of `text` in `order`, by the lengths given, its
/// rewrites on or off (`docs/sql-conditions-plan.md`, section 9).
fn estimate(tx: &Tx<Sim>, text: &str, order: &[usize], lengths: &[u64], on: bool) -> f64 {
    let choices = Choices {
        order: LoopOrder::Given(order.to_vec()),
        reads: Reads::Chosen,
        lengths: Some(lengths.to_vec()),
        rewrites: if on { Rewrites::On } else { Rewrites::Off },
        ..Choices::default()
    };
    note::estimates();
    plan_with(tx, text, &choices);
    let estimates = note::estimates();
    assert_eq!(estimates.len(), 1, "{text}");
    estimates[0]
}

/// The order of the loops of `text`'s plan under `choices`, as the stored names of the
/// tables, and how each step is read: `scan`, `held` or `lookup`.
fn loops(tx: &Tx<Sim>, text: &str, choices: &Choices) -> Vec<(String, &'static str)> {
    let Node::Join { steps, .. } = plan_with(tx, text, choices).0 else {
        panic!("not a join: {text}");
    };
    steps
        .iter()
        .map(|s| {
            let name = match &s.source {
                Source::Table(t, _) => t.name().to_string(),
                Source::System(t, _) => t.name().to_string(),
                Source::Derived(d) => d.name.clone(),
            };
            let read = match &s.read {
                Reading::Lookup { .. } => "lookup",
                Reading::Held { .. } => "held",
            };
            (name, read)
        })
        .collect()
}

fn names(loops: &[(String, &'static str)]) -> Vec<String> {
    loops.iter().map(|(n, _)| n.clone()).collect()
}

#[test]
fn the_runs_and_the_groups() {
    let run_of = |v: &[usize]| Segment::Run(v.to_vec());
    let group = |members: &[usize], by| Group {
        members: members.to_vec(),
        by,
    };
    for (text, segments, groups) in [
        (
            "SELECT * FROM a, b JOIN c ON TRUE",
            vec![run_of(&[0, 1, 2])],
            vec![],
        ),
        (
            "SELECT * FROM a JOIN b ON TRUE LEFT JOIN c ON TRUE JOIN d ON TRUE, e",
            vec![run_of(&[0, 1]), Segment::Outer(2), run_of(&[3, 4])],
            vec![group(&[2], 2)],
        ),
        (
            "SELECT * FROM a JOIN b ON TRUE RIGHT JOIN c ON TRUE",
            vec![Segment::Outer(2), run_of(&[0, 1])],
            vec![group(&[0, 1], 2)],
        ),
        (
            "SELECT * FROM a LEFT JOIN b ON TRUE RIGHT JOIN c ON TRUE JOIN d ON TRUE",
            vec![
                Segment::Outer(2),
                run_of(&[0]),
                Segment::Outer(1),
                run_of(&[3]),
            ],
            vec![group(&[1], 1), group(&[0, 1], 2)],
        ),
        (
            "SELECT * FROM a RIGHT JOIN b ON TRUE RIGHT JOIN c ON TRUE",
            vec![Segment::Outer(2), Segment::Outer(1), run_of(&[0])],
            vec![group(&[0], 1), group(&[0, 1], 2)],
        ),
        (
            "SELECT * FROM a CROSS JOIN b JOIN c ON TRUE, d LEFT JOIN e ON TRUE",
            vec![run_of(&[0, 1, 2, 3]), Segment::Outer(4)],
            vec![group(&[4], 4)],
        ),
    ] {
        let layout = Layout::of(&joined(text));
        assert_eq!(
            (layout.segments, layout.groups),
            (segments, groups),
            "{text}"
        );
    }
    // A `CROSS JOIN`'s table after every table of its run written before it, and no
    // other; a table after one is free.
    let layout = Layout::of(&joined("SELECT * FROM a CROSS JOIN b JOIN c ON TRUE"));
    for (order, allowed) in [
        (vec![0, 1, 2], true),
        (vec![2, 0, 1], true),
        (vec![0, 2, 1], true),
        (vec![1, 0, 2], false),
        (vec![2, 1, 0], false),
    ] {
        assert_eq!(layout.allows(&order), allowed, "{order:?}");
    }
    let layout = Layout::of(&joined(
        "SELECT * FROM a, b LEFT JOIN c ON TRUE JOIN d ON TRUE",
    ));
    assert!(layout.allows(&[1, 0, 2, 3]));
    assert!(!layout.allows(&[0, 1, 3, 2]));
    assert!(!layout.allows(&[3, 0, 1, 2]));
}

/// The tables of the plan's opening: `users (id, name, country)` with indexes on `id`
/// and `country`, `orders (id, user_id)` with one on `user_id`.
fn opening(tx: &mut Tx<Sim>) {
    for text in [
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT, country TEXT)",
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER)",
        "CREATE INDEX users_country ON users (country)",
        "CREATE INDEX orders_user ON orders (user_id)",
    ] {
        run(tx, text).unwrap();
    }
}

#[test]
fn the_openings_query() {
    let (_c, _magoi, db) = setup_tables("sql_join_order_opening");
    let mut tx = db.begin().unwrap();
    opening(&mut tx);
    let with_where = "SELECT u.name, count(*) FROM orders o JOIN users u ON u.id = o.user_id \
        WHERE u.country = 'NZ' GROUP BY u.name";
    let without = "SELECT u.name, count(*) FROM orders o JOIN users u ON u.id = o.user_id \
        GROUP BY u.name";
    // At its lengths, orders 100,000 and users 1,000: from `users`, `orders` looked up.
    let at = [100_000, 1_000];
    let changed = [1_000, 100_000];
    let got = loops(&tx, with_where, &chosen(&at));
    assert_eq!(got, [("users".into(), "held"), ("orders".into(), "lookup")]);
    assert_eq!(
        names(&loops(&tx, with_where, &chosen(&changed))),
        ["users", "orders"]
    );
    assert_eq!(
        names(&loops(&tx, without, &chosen(&at))),
        ["users", "orders"]
    );
    let got = loops(&tx, without, &chosen(&changed));
    assert_eq!(got, [("orders".into(), "held"), ("users".into(), "lookup")]);
    // The order written is not the order run: written the other way, one plan.
    let other = "SELECT u.name, count(*) FROM users u JOIN orders o ON u.id = o.user_id \
        WHERE u.country = 'NZ' GROUP BY u.name";
    assert_eq!(
        names(&loops(&tx, other, &chosen(&[1_000, 100_000]))),
        ["users", "orders"]
    );
}

#[test]
fn held_looked_up_and_read_again() {
    let (_c, _magoi, db) = setup_tables("sql_join_order_reads");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE o (id INTEGER PRIMARY KEY, k INTEGER)",
        "CREATE TABLE u (id INTEGER PRIMARY KEY, k INTEGER, c INTEGER)",
        "CREATE INDEX u_k ON u (k)",
        "CREATE TABLE x (v INTEGER)",
        "CREATE TABLE y (w INTEGER)",
    ] {
        run(&mut tx, text).unwrap();
    }
    // A small table held, its own conjunct keeping few rows; a large one looked up.
    let text = "SELECT * FROM o CROSS JOIN u WHERE u.k = o.k AND u.c = 1";
    let got = loops(&tx, text, &chosen(&[1_000, 1_000]));
    assert_eq!(got, [("o".into(), "held"), ("u".into(), "held")]);
    let got = loops(&tx, text, &chosen(&[1_000, 10_000_000]));
    assert_eq!(got, [("o".into(), "held"), ("u".into(), "lookup")]);
    // A table predicted to be read again goes outermost: `x`'s rows its conjunct keeps
    // pass the budget.
    let text = "SELECT * FROM y, x WHERE x.v <> 0";
    assert_eq!(
        names(&loops(&tx, text, &chosen(&[10, 2_000_000]))),
        ["x", "y"]
    );
    assert_eq!(
        names(&loops(&tx, text, &chosen(&[10, 200_000]))),
        ["y", "x"]
    );
    // The same turning on a quantified comparison's share (`docs/sql-quantified-plan.md`,
    // section 8): a quarter of 1,500,000 rows is held, a half is read again.
    let text = "SELECT * FROM y, x WHERE x.v > ALL (SELECT w FROM y)";
    assert_eq!(
        names(&loops(&tx, text, &chosen(&[10, 1_500_000]))),
        ["y", "x"]
    );
    let text = "SELECT * FROM y, x WHERE x.v <> ANY (SELECT w FROM y)";
    assert_eq!(
        names(&loops(&tx, text, &chosen(&[10, 1_500_000]))),
        ["x", "y"]
    );
    // A tie goes to the order written.
    let text = "SELECT * FROM x, y";
    assert_eq!(names(&loops(&tx, text, &chosen(&[50, 50]))), ["x", "y"]);
    let text = "SELECT * FROM y, x";
    assert_eq!(names(&loops(&tx, text, &chosen(&[50, 50]))), ["y", "x"]);
}

#[test]
fn cross_join_and_outer_joins_hold_their_places() {
    let (_c, _magoi, db) = setup_tables("sql_join_order_places");
    let mut tx = db.begin().unwrap();
    super::joins::abc(&mut tx);
    // `b` would start the loops, but a `CROSS JOIN` keeps it after `a`; `c` after it is
    // free.
    let text = "SELECT * FROM a CROSS JOIN b JOIN c ON c.b_id = b.id";
    assert_eq!(
        names(&loops(&tx, text, &chosen(&[100_000, 1, 100_000]))),
        ["a", "b", "c"]
    );
    let text = "SELECT * FROM a CROSS JOIN b JOIN c ON c.b_id = b.id AND c.id = 2         WHERE a.id = c.id";
    let got = loops(&tx, text, &chosen(&[100_000, 100, 100_000]));
    assert_eq!(
        got,
        [
            ("c".into(), "held"),
            ("a".into(), "lookup"),
            ("b".into(), "lookup")
        ]
    );
    // With stage 1's rewrites alone no table crosses an outer join: `b` after `c`, however
    // good a start. With the proofs, `b`, whose `ON` reads nothing of `c`, may be read
    // across `c`'s `LEFT` join (`docs/sql-proofs-plan.md`, section 15), and starts.
    let text = "SELECT * FROM a LEFT JOIN c ON c.b_id = a.id JOIN b ON b.a_id = a.id AND b.id = 1";
    let stage_1 = Choices {
        rewrites: Rewrites::Conditions,
        ..chosen(&[100_000, 100_000, 1])
    };
    assert_eq!(names(&loops(&tx, text, &stage_1)), ["a", "c", "b"]);
    assert_eq!(
        names(&loops(&tx, text, &chosen(&[100_000, 100_000, 1]))),
        ["b", "a", "c"]
    );
    let text = "SELECT * FROM a, b RIGHT JOIN c ON c.b_id = b.id";
    let got = names(&loops(&tx, text, &chosen(&[1, 1, 100_000]))).join(" ");
    assert!(got.starts_with("c "), "{got}");
}

#[test]
fn runs_of_exact_tables_and_of_one_more() {
    let (_c, _magoi, db) = setup_tables("sql_join_order_long");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE t (k INTEGER)").unwrap();
    for n in [EXACT_TABLES, EXACT_TABLES + 1] {
        let from: Vec<String> = (0..n).map(|i| format!("t t{i}")).collect();
        let text = format!("SELECT count(*) FROM {}", from.join(", "));
        // Equal lengths: the order written.
        let written: Vec<String> = (0..n).map(|_| "t".to_string()).collect();
        let got = loops(&tx, &text, &chosen(&vec![10; n]));
        assert_eq!(names(&got), written);
        // It runs.
        let got = super::support::query(&mut tx, &text);
        assert_eq!(got, [[Value::Integer(0)]]);
    }
}

#[test]
fn the_share_of_each_form() {
    let (_c, _magoi, db) = setup_tables("sql_join_order_shares");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE p (id INTEGER PRIMARY KEY, k INTEGER, t TEXT)",
        "CREATE TABLE q (id INTEGER PRIMARY KEY, k INTEGER)",
        "CREATE UNIQUE INDEX q_k ON q (k)",
    ] {
        run(&mut tx, text).unwrap();
    }
    let lengths = [1_000, 100];
    for (conjunct, share) in [
        ("p.k = 1", 1.0 / 100.0),
        ("p.id = 1", 1.0 / 1_000.0),
        ("p.k = q.k", 1.0 / 100.0),
        ("q.k = p.id", 1.0 / 1_000.0),
        ("p.k IN (1, 2, 3)", 3.0 / 100.0),
        ("q.id IN (1, 2, 3)", 3.0 / 100.0),
        (
            "p.k IN (1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, \
            21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, \
            41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, \
            61, 62, 63, 64, 65, 66, 67, 68, 69, 70, 71, 72, 73, 74, 75, 76, 77, 78, 79, 80, \
            81, 82, 83, 84, 85, 86, 87, 88, 89, 90, 91, 92, 93, 94, 95, 96, 97, 98, 99, 100, \
            101)",
            1.0,
        ),
        ("p.k IS NULL", 1.0 / 100.0),
        ("p.k IS NOT NULL", 1.0),
        ("p.k < 5", 0.25),
        ("p.k >= q.k", 0.25),
        ("p.k BETWEEN 1 AND 5", 1.0 / 16.0),
        ("p.t LIKE 'ab%'", 1.0 / 16.0),
        ("p.t LIKE '%b'", 0.5),
        ("p.k <> 1", 0.5),
        ("p.k = p.id", 0.5),
        ("p.k + 1 = 2", 0.5),
        // Quantified comparisons (`docs/sql-quantified-plan.md`, section 8): a bound's
        // as a comparison with a value, `= ANY` an `IN`'s, the rest a half.
        ("p.k > ALL (SELECT k FROM q)", 0.25),
        ("p.k <= ANY (SELECT k FROM q)", 0.25),
        ("p.k = ANY (SELECT k FROM q)", 10.0 / 100.0),
        ("p.k <> ALL (SELECT k FROM q)", 0.5),
        ("p.k = ALL (SELECT k FROM q)", 0.5),
        ("p.k <> ANY (SELECT k FROM q)", 0.5),
        ("p.k + 1 > ALL (SELECT k FROM q)", 0.5),
        ("p.k > ALL (SELECT k FROM q WHERE q.id = p.id)", 0.5),
    ] {
        let text = format!("SELECT * FROM p, q WHERE {conjunct}");
        let plan = plan_with(&tx, &text, &super::joins::given(&[0, 1], Reads::Held));
        let Node::Join { steps, .. } = &plan.0 else {
            panic!();
        };
        let bound: Vec<&Bound> = steps
            .iter()
            .flat_map(|s| match &s.read {
                Reading::Held {
                    filter, joining, ..
                } => [filter.as_ref(), joining.as_ref()],
                Reading::Lookup {
                    filter, joining, ..
                } => [filter.as_ref(), joining.as_ref()],
            })
            .flatten()
            .collect();
        assert_eq!(bound.len(), 1, "{conjunct}");
        let sources: Vec<Source> = steps.iter().map(|s| s.source.clone()).collect();
        let got = share_of(&sources, &[0, 3], &lengths, tx.db().collations(), bound[0]);
        assert!(
            (got - share).abs() < 1e-12,
            "{conjunct}: {got} against {share}"
        );
    }
}

#[test]
fn the_lengths_a_plan_reads() {
    let (_c, _magoi, db) = setup_tables("sql_join_order_lengths");
    let mut tx = db.begin().unwrap();
    super::joins::abc(&mut tx);
    run(&mut tx, "CREATE TABLE n (v INTEGER)").unwrap();
    note::take();
    note::lengths();
    // One `index_len` for each table with an index, and no row read.
    plan_with(
        &tx,
        "SELECT * FROM a, b JOIN c ON c.b_id = b.id",
        &Choices::default(),
    );
    assert_eq!((note::lengths(), note::take()), (3, (0, 0)));
    // Counted, whatever the lengths (`docs/sql-counts-plan.md`, section 5): the same lengths,
    // a count of `a`'s one range of its key, and still no row read. Under the default
    // choices these short tables are counted not at all.
    note::counts();
    let text = "SELECT * FROM a, b JOIN c ON c.b_id = b.id WHERE a.id > 1";
    let counted = Choices {
        counts: Some(crate::sql::plan::Counts::Always),
        ..Choices::default()
    };
    plan_with(&tx, text, &counted);
    assert_eq!(
        (note::lengths(), note::counts(), note::take()),
        (3, 1, (0, 0))
    );
    plan_with(&tx, text, &Choices::default());
    assert_eq!(
        (note::lengths(), note::counts(), note::take()),
        (3, 0, (0, 0))
    );
    // A table with no index, and a system table: no length read.
    plan_with(
        &tx,
        "SELECT * FROM a, n, system.tables",
        &Choices::default(),
    );
    assert_eq!((note::lengths(), note::take()), (1, (0, 0)));
    // One table: nothing read at all.
    crate::sql::create_plan(
        &tx,
        &crate::sql::prepare("SELECT * FROM a WHERE x = 1").unwrap(),
        &crate::sql::Params::new(),
    )
    .unwrap();
    assert_eq!((note::lengths(), note::take()), (0, (0, 0)));
    // The order and the reads given: no length read.
    plan_with(
        &tx,
        "SELECT * FROM a, b",
        &super::joins::given(&[0, 1], Reads::Held),
    );
    assert_eq!(note::lengths(), 0);
}

/// A compound in `FROM` is taken to have the sum of its arms' lengths, or its `LIMIT`'s
/// count if that is less (`docs/sql-union-plan.md`, assumption 9); a join of one is
/// planned and run; and a join in an arm is planned by its own estimate, an order given
/// for the statement not reaching it (assumption 20).
#[test]
fn a_compound_in_the_estimate() {
    use crate::sql::plan::choose::UNCOUNTED_ROWS;
    use crate::sql::plan::numbers::gather_tx as gather;
    let (_c, _magoi, db) = setup_tables("sql_join_order_union");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE p (id INTEGER)",
        "CREATE TABLE q (id INTEGER)",
        "INSERT INTO p VALUES (1), (2)",
        "INSERT INTO q VALUES (2), (3)",
    ] {
        run(&mut tx, text).unwrap();
    }
    for (compound, length) in [
        (
            "SELECT id FROM p UNION ALL SELECT id FROM q",
            2 * UNCOUNTED_ROWS,
        ),
        (
            "SELECT id FROM p UNION SELECT count(*) FROM q",
            UNCOUNTED_ROWS + 1,
        ),
        ("SELECT id FROM p UNION SELECT id FROM q LIMIT 5", 5),
        (
            "SELECT id FROM p UNION SELECT id FROM q UNION SELECT id FROM p LIMIT 5000",
            3 * UNCOUNTED_ROWS,
        ),
    ] {
        let text = format!("SELECT * FROM ({compound}) s");
        let Node::Query { source, .. } = plan_with(&tx, &text, &Choices::default()).0 else {
            panic!("{text}");
        };
        assert_eq!(gather(&tx, &[source]).unwrap().lengths, [length], "{text}");
    }
    let text = "SELECT p.id FROM p JOIN (SELECT id FROM p UNION SELECT id FROM q) s ON s.id = p.id";
    let mut rows = super::support::query(&mut tx, text);
    rows.sort_by_key(|r| format!("{r:?}"));
    assert_eq!(rows, [[Value::Integer(1)], [Value::Integer(2)]]);
    // The order given is the statement's: an arm's join is ordered by its estimate, here
    // the order written of two tables of one length.
    let text = "SELECT p.id FROM p JOIN q ON q.id = p.id UNION ALL SELECT id FROM q";
    let given = Choices {
        order: LoopOrder::Given(vec![1, 0]),
        reads: Reads::Chosen,
        lengths: None,
        ..Default::default()
    };
    let Node::Union(compound) = plan_with(&tx, text, &given).0 else {
        panic!("{text}");
    };
    let Node::Join { steps, .. } = &compound.arms[0] else {
        panic!("{compound:?}");
    };
    let names: Vec<&str> = steps.iter().map(|s| s.source.name()).collect();
    assert_eq!(names, ["p", "q"]);
    let written = plan_with(&tx, "SELECT p.id FROM p JOIN q ON q.id = p.id", &given);
    let Node::Join { steps, .. } = written.0 else {
        panic!("not a join");
    };
    let names: Vec<&str> = steps.iter().map(|s| s.source.name()).collect();
    assert_eq!(names, ["q", "p"]);
}

/// Section 9 of `docs/sql-conditions-plan.md`: a condition and its copies count once, and
/// of the equalities of one class that join a table to those before it one counts. On
/// tables with no index on `x`, so that every read is the same and the estimate differs
/// by the rows alone: `p.x = q.x AND p.x = 5` costs what it costs with nothing inferred,
/// its copy `q.x = 5` weighing 1 at `q`, and less once `q.x = 5` is written; a ring of
/// three equalities costs what the two of a chain cost, the third inferred or written,
/// where a fourth table after them is read for the rows they leave.
#[test]
fn the_estimate_counts_a_condition_once() {
    let (_c, _magoi, db) = setup_tables("sql_join_order_counted_once");
    let mut tx = db.begin().unwrap();
    for name in ["p", "q", "r", "s"] {
        run(
            &mut tx,
            &format!("CREATE TABLE {name} (id INTEGER PRIMARY KEY, x INTEGER)"),
        )
        .unwrap();
    }
    let lengths = [1_000, 1_000, 1_000, 1_000];
    let copied = "SELECT p.id FROM p, q WHERE p.x = q.x AND p.x = 5";
    let written = "SELECT p.id FROM p, q WHERE p.x = q.x AND p.x = 5 AND q.x = 5";
    let on = estimate(&tx, copied, &[0, 1], &lengths, true);
    assert_eq!(on, estimate(&tx, copied, &[0, 1], &lengths, false));
    assert!(estimate(&tx, written, &[0, 1], &lengths, true) < on, "{on}");
    // A ring of equalities counts as the chain it holds, with its third inferred or not.
    let ring = "SELECT p.id FROM p, q, r, s                 WHERE p.x = q.x AND q.x = r.x AND p.x = r.x AND s.id = r.id";
    let chain = "SELECT p.id FROM p, q, r, s WHERE p.x = q.x AND q.x = r.x AND s.id = r.id";
    for order in [[0, 1, 2, 3], [2, 0, 1, 3], [1, 2, 0, 3]] {
        let ring_on = estimate(&tx, ring, &order, &lengths, true);
        assert_eq!(
            ring_on,
            estimate(&tx, chain, &order, &lengths, true),
            "{order:?}"
        );
        // Off, the ring's three each count.
        assert!(
            estimate(&tx, ring, &order, &lengths, false) < ring_on,
            "{order:?}"
        );
        // Off, the chain joins `p` to `r` by nothing where they are read before `q`: the
        // equality inferred between them makes that order no product of the two.
        let chain_off = estimate(&tx, chain, &order, &lengths, false);
        if order[..2] == [2, 0] {
            assert!(chain_off > ring_on, "{order:?}");
        } else {
            assert_eq!(chain_off, ring_on, "{order:?}");
        }
    }
}

/// The statistics plan's opening (`docs/sql-statistics-plan.md`): `orders`, 50,000 rows of
/// 5 statuses with an index on `status`, and `rates`, 5 rows, `status` unique. Not
/// analysed, `orders` is taken to have a tenth of its length as values of `status`, 10
/// rows a rate, and is looked up for each rate; analysed, 10,000 rows a rate, and it is
/// read once and held.
#[test]
fn statistics_move_the_openings_join() {
    use crate::model::tables::Statistics;
    use crate::sql::plan::Analysed;
    let (_c, _magoi, db) = setup_tables("sql_join_order_statistics");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE rates (status TEXT PRIMARY KEY, rate REAL)",
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, status TEXT)",
        "CREATE INDEX orders_status ON orders (status)",
    ] {
        run(&mut tx, text).unwrap();
    }
    let text = "SELECT * FROM rates r JOIN orders o ON o.status = r.status";
    let lengths = [5, 50_000];
    let got = loops(&tx, text, &chosen(&lengths));
    assert_eq!(got, [("rates".into(), "held"), ("orders".into(), "lookup")]);
    let orders = Statistics::given(
        50_000,
        &[("orders_pkey", &[50_000]), ("orders_status", &[5])],
    );
    let analysed = Choices {
        statistics: Some(Analysed::Given(vec![None, Some(orders)])),
        ..chosen(&lengths)
    };
    let got = loops(&tx, text, &analysed);
    assert!(
        got.iter()
            .all(|(name, read)| name != "orders" || *read == "held"),
        "{got:?}"
    );
}

/// A held row's cost (`docs/sql-heuristics-plan.md`, section 7, the statistics plan's 7a and
/// 7b), on `rates` (5 rows) and `orders` by a status of 5 values, analysed: holding
/// `orders`' 100,000 rows costs `HOLD` each, so `orders` goes first and `rates`' 5 rows are
/// held, where both orders cost the same before and the order written held `orders`; and
/// with one rate, `orders` of 1,000,000 rows read again past `HOLD_BYTES` pays `TRY` for
/// each row tried against the outer row, so the lookup is taken, where the read again cost
/// 1,000,000 against its 1,000,130.
#[test]
fn a_held_rows_cost() {
    use crate::model::tables::Statistics;
    use crate::sql::plan::{Analysed, Tuning};
    let (_c, _magoi, db) = setup_tables("sql_join_order_hold");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE rates (k INTEGER PRIMARY KEY, v INTEGER)",
        "CREATE INDEX rates_v ON rates (v)",
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, status INTEGER)",
        "CREATE INDEX orders_status ON orders (status)",
    ] {
        run(&mut tx, text).unwrap();
    }
    let with = |lengths: &[u64], holds: bool| {
        let rates = Statistics::given(5, &[("rates_pkey", &[5]), ("rates_v", &[5])]);
        let orders = Statistics::given(
            lengths[1],
            &[("orders_pkey", &[lengths[1]]), ("orders_status", &[5])],
        );
        Choices {
            statistics: Some(Analysed::Given(vec![Some(rates), Some(orders)])),
            tuning: Some(Tuning {
                holds,
                ..Tuning::ALL
            }),
            ..chosen(lengths)
        }
    };
    let held = |name: &str| (name.to_string(), "held");
    let text = "SELECT count(*) FROM rates r JOIN orders o ON o.status = r.k";
    let lengths = [5, 100_000];
    assert_eq!(
        loops(&tx, text, &with(&lengths, true)),
        [held("orders"), held("rates")]
    );
    assert_eq!(
        loops(&tx, text, &with(&lengths, false)),
        [held("rates"), held("orders")]
    );
    let text = "SELECT count(*) FROM rates r JOIN orders o ON o.status = r.k WHERE r.v = 2";
    let lengths = [5, 1_000_000];
    assert_eq!(
        loops(&tx, text, &with(&lengths, true)),
        [held("rates"), ("orders".to_string(), "lookup")]
    );
    assert_eq!(
        loops(&tx, text, &with(&lengths, false)),
        [held("rates"), held("orders")]
    );
}

/// A run past `EXACT_TABLES`, ordered a table at a time: nine tables of 40 rows down to 1, each
/// joined to the one written before it, with the lengths as they are. The order is not the one
/// written, nor the longest table first, and it gives the rows the loops as written give; a
/// `CROSS JOIN` in its middle keeps its table after those before it; and ten tables under an
/// `ORDER BY` and a `LIMIT`, sorted, and with the longest, whose key it is, read in its order and
/// the rest ordered behind it.
#[test]
fn a_run_past_the_exact_tables_reordered() {
    let (_c, _magoi, db) = setup_tables("sql_join_order_greedy");
    let mut tx = db.begin().unwrap();
    let n = EXACT_TABLES + 2;
    for t in 0..n {
        let length = (40 >> t).max(1);
        let rows: Vec<String> = (1..=length).map(|i| format!("({i}, {i})")).collect();
        for text in [
            format!("CREATE TABLE t{t} (id INTEGER PRIMARY KEY, k INTEGER)"),
            format!("INSERT INTO t{t} VALUES {}", rows.join(", ")),
        ] {
            run(&mut tx, &text).unwrap();
        }
    }
    let from = |tables: usize, cross: Option<usize>| -> String {
        let mut from = "t0".to_string();
        for t in 1..tables {
            match cross {
                Some(c) if c == t => from += &format!(" CROSS JOIN t{t}"),
                _ => from += &format!(" JOIN t{t} ON t{t}.k = t{}.id", t - 1),
            }
        }
        from
    };
    let written = Choices {
        order: LoopOrder::Written,
        ..Choices::default()
    };
    let place = |order: &[String], table: &str| order.iter().position(|n| n == table).unwrap();
    for (from, cross, tail) in [
        (from(EXACT_TABLES + 1, None), None, ""),
        (from(EXACT_TABLES + 1, Some(4)), Some(4), ""),
        (from(n, None), None, " ORDER BY t0.id DESC LIMIT 1"),
        (
            from(n, Some(5)),
            Some(5),
            " ORDER BY t0.id DESC, t5.id LIMIT 2",
        ),
    ] {
        let text = format!("SELECT t0.id, t3.k, t8.id FROM {from}{tail}");
        let order = names(&loops(&tx, &text, &Choices::default()));
        let as_written: Vec<String> = (0..order.len()).map(|t| format!("t{t}")).collect();
        assert_ne!(order, as_written, "{text}");
        assert!(place(&order, "t0") > 0, "{text}: {order:?}");
        if let Some(c) = cross {
            let after = place(&order, &format!("t{c}"));
            assert!(
                (0..c).all(|t| place(&order, &format!("t{t}")) < after),
                "{text}: {order:?}"
            );
        }
        let rows = |tx: &mut Tx<Sim>, choices: &Choices| {
            let mut rows = super::support::rows_with(tx, &text, choices, 64, u64::MAX).unwrap();
            rows.sort_by_key(|r| format!("{r:?}"));
            rows
        };
        let want = rows(&mut tx, &written);
        assert!(!want.is_empty(), "{text}");
        assert_eq!(rows(&mut tx, &Choices::default()), want, "{text}");
        if !tail.is_empty() {
            let in_order = Choices {
                in_order: Some(InOrder {
                    margin: false,
                    ..InOrder::ALL
                }),
                ..Choices::default()
            };
            let order = names(&loops(&tx, &text, &in_order));
            assert_eq!(place(&order, "t0"), 0, "{text}: {order:?}");
            assert_eq!(rows(&mut tx, &in_order), want, "{text}");
        }
    }
}
