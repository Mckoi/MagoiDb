//! The estimate of any query (`docs/sql-estimate-plan.md`): the cost of a read as one
//! function (section 4), the estimate a plan holds, each row of section 5's tables, which
//! blocks are estimated (section 3), an estimate equal to any other, and `EXPLAIN
//! ESTIMATE`'s lines (section 8). The numbers are worked out by hand from the plan's rules
//! and the constants (`SEARCH` 100, `BY_ID` 10, a value a tenth of a table's rows), and,
//! where the heuristics plan's sections are on (the default choices), a search by the
//! table's length (`SEARCH_BY_LENGTH`, 11 on a table of up to 1,000 rows).

use super::support::{Sim, plan_with, query, run, setup_tables};
use crate::model::tables::{Tx, Value};
use crate::sql::exec::note;
use crate::sql::plan::choose::{BY_ID, SEARCH, SEARCH_BY_LENGTH, SLOT, gathered, read_cost};
use crate::sql::plan::estimate::{self, Estimate, Gathered, Word};
use crate::sql::plan::{Choices, LoopOrder, Node, Reads, Tuning};
use crate::sql::{self, Params};

/// `users` and `orders` as `docs/sql-estimate-plan.md`'s examples have them, a few rows
/// each, and `p` (4 rows) and `q` (6 rows) of real lengths.
fn tables(name: &str) -> (impl Sized, impl Sized, Tx<Sim>) {
    let (c, engine, db) = setup_tables(name);
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT, age INTEGER, city TEXT, \
         k INTEGER)",
        "CREATE INDEX users_age ON users (age)",
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, \
         total INTEGER, at INTEGER)",
        "CREATE INDEX orders_user ON orders (user_id, at)",
        "INSERT INTO users VALUES (1, 'a', 30, 'x', 30), (2, 'b', 31, 'y', 1), \
         (3, 'c', 30, 'z', 2), (4, 'd', 40, 'x', 3)",
        "INSERT INTO orders VALUES (1, 1, 5, 1), (2, 1, 6, 2), (3, 2, 7, 3)",
        "CREATE TABLE p (id INTEGER PRIMARY KEY, v INTEGER)",
        "CREATE TABLE q (id INTEGER PRIMARY KEY, v INTEGER)",
        "INSERT INTO p VALUES (1, 1), (2, 2), (3, 3), (4, 4)",
        "INSERT INTO q VALUES (1, 1), (2, 2), (3, 3), (4, 4), (5, 5), (6, 6)",
    ] {
        run(&mut tx, text).unwrap();
    }
    (c, engine, tx)
}

/// The lengths given, every other choice the planner's.
fn lengths(lengths: &[u64]) -> Choices {
    Choices {
        lengths: Some(lengths.to_vec()),
        ..Choices::default()
    }
}

/// The plan of `EXPLAIN ESTIMATE <text>` under `choices`: the statement's node, every
/// block estimated.
fn estimated(tx: &Tx<Sim>, text: &str, choices: &Choices) -> Node {
    plan_with(tx, &format!("EXPLAIN ESTIMATE {text}"), choices).0
}

/// The rows a one-table read gathers, and the estimate of its block.
fn one(node: &Node) -> (Gathered, Estimate) {
    match node {
        Node::Query { estimate, .. } => (estimate.gathered(), estimate.estimate()),
        other => panic!("not a query of one source: {other:?}"),
    }
}

/// Asserts `estimate` is `rows` and `cost`, to a millionth.
#[track_caller]
fn assert_estimate(estimate: Estimate, rows: f64, cost: f64) {
    let close = |a: f64, b: f64| (a - b).abs() <= 1e-6 * b.abs().max(1.0);
    assert!(
        close(estimate.rows, rows) && close(estimate.cost, cost),
        "{estimate:?}, not {rows} rows at {cost}"
    );
}

/// Section 4: a scan costs its length; an index's ranges a search each and the rows
/// gathered `BY_ID` each, or the length if that is less; a unique index with a point on
/// every column one row a range. The join's estimate calls the same function: the
/// estimates `join_order` pins (`note::estimates`) are what they were before it was cut
/// out.
#[test]
fn a_read_costs_one_function() {
    // Each slot read priced `SLOT` where the new-reads plan's term is on
    // (`docs/sql-new-reads-plan.md`, section 2).
    for (tuning, slot) in [(Tuning::ALL, SLOT), (Tuning::NONE, 0.0)] {
        assert_eq!(read_cost(tuning, 1_000.0, None, 1_000.0, SEARCH), 1_000.0);
        assert_eq!(
            read_cost(tuning, 1_000.0, Some(2.0), 10.0, SEARCH),
            2.0 * SEARCH + 10.0 * slot + 10.0 * BY_ID
        );
        assert_eq!(
            read_cost(tuning, 100.0, Some(1.0), 50.0, SEARCH),
            SEARCH + 50.0 * slot + 100.0
        );
    }
    assert_eq!(gathered(1_000.0, 0.01, 3.0, false), 10.0);
    assert_eq!(gathered(1_000.0, 0.01, 3.0, true), 3.0);
    assert_eq!(gathered(1_000.0, 0.001, 3.0, true), 1.0);
}

/// Section 5's first row, one table: by a scan, by ranges, by a unique key, the share of
/// each conjunct left in the filter, and a condition with its copy counted once.
#[test]
fn one_table() {
    let (_c, _magoi, tx) = tables("sql_estimates_one");
    let choices = lengths(&[100_000]);
    let at = |text: &str| one(&estimated(&tx, text, &choices));
    // A scan: its length, kept whole.
    let (read, block) = at("SELECT * FROM users");
    assert_eq!((read.rows, read.word), (100_000.0, Word::Guessed));
    assert_estimate(block, 100_000.0, 100_000.0);
    // A point of `age`, a column of 10,000 values: 10 rows, a search and 10 by id.
    let (read, block) = at("SELECT * FROM users WHERE age = 30");
    assert_eq!((read.rows, read.word), (10.0, Word::Guessed));
    assert_estimate(block, 10.0, 200.0);
    // A unique key: one row a range.
    let (read, block) = at("SELECT * FROM users WHERE id = 5");
    assert_eq!((read.rows, read.word), (1.0, Word::Unique));
    assert_estimate(block, 1.0, 110.0);
    // Three points: three searches, 30 rows.
    let (read, block) = at("SELECT * FROM users WHERE age IN (1, 2, 3)");
    assert!((read.rows - 30.0).abs() < 1e-9, "{read:?}");
    assert_estimate(block, 30.0, 600.0);
    // A range of a sixteenth: 6,250 rows.
    let (read, block) = at("SELECT * FROM users WHERE age BETWEEN 1 AND 5");
    assert_eq!(read.rows, 6_250.0);
    assert_estimate(block, 6_250.0, 62_600.0);
    // One of a quarter: 25,000 rows, read for no more than the table's length.
    let (read, block) = at("SELECT * FROM users WHERE age > 1");
    assert_eq!(read.rows, 25_000.0);
    assert_estimate(block, 25_000.0, 100_100.0);
    // A conjunct left in the filter keeps its share of the rows read.
    let (read, block) = at("SELECT * FROM users WHERE age = 30 AND city = 'x'");
    assert_eq!(read.rows, 10.0);
    assert_estimate(block, 0.001, 200.0);
    // `k = 30` copied to `age = 30` through `age = k`: the copy is read, the condition and
    // its copy count once, and the equality of one table's columns keeps a half.
    let (read, block) = at("SELECT * FROM users WHERE age = k AND k = 30");
    assert_eq!(read.rows, 10.0);
    assert_estimate(block, 5.0, 200.0);
    // An index that answers nothing it is read for: `a IN ()` reads nothing.
    let (read, block) = at("SELECT * FROM users WHERE age IN ()");
    assert_eq!(read.rows, 0.0);
    assert_estimate(block, 0.0, 0.0);
}

/// Section 5's tail: a grouping by a unique column, by another, by an expression and with
/// no key; a `HAVING`; a `DISTINCT`; a `LIMIT` with an offset; and the cut of a `LIMIT`
/// with no sort key, none for a sort or a grouping.
#[test]
fn the_tail() {
    let (_c, _magoi, tx) = tables("sql_estimates_tail");
    let choices = lengths(&[100_000]);
    let at = |text: &str| one(&estimated(&tx, text, &choices)).1;
    let scan = 100_000.0;
    assert_estimate(
        at("SELECT id, count(*) FROM users GROUP BY id"),
        100_000.0,
        scan,
    );
    assert_estimate(
        at("SELECT age, count(*) FROM users GROUP BY age"),
        10_000.0,
        scan,
    );
    assert_estimate(
        at("SELECT age, city, count(*) FROM users GROUP BY age, city"),
        100_000.0,
        scan,
    );
    assert_estimate(
        at("SELECT count(*) FROM users GROUP BY age + 1"),
        100_000.0,
        scan,
    );
    assert_estimate(at("SELECT count(*) FROM users"), 1.0, scan);
    assert_estimate(
        at("SELECT age FROM users GROUP BY age HAVING count(*) > 1"),
        5_000.0,
        scan,
    );
    assert_estimate(
        at("SELECT age FROM users GROUP BY age HAVING count(*) > 1 AND max(id) > 2"),
        2_500.0,
        scan,
    );
    assert_estimate(at("SELECT DISTINCT age FROM users"), 10_000.0, scan);
    assert_estimate(at("SELECT DISTINCT age + 1 FROM users"), 100_000.0, scan);
    // A `LIMIT` with no sort key stops early: 15 rows of 100,000 read.
    assert_estimate(at("SELECT * FROM users LIMIT 10 OFFSET 5"), 10.0, 15.0);
    assert_estimate(at("SELECT * FROM users LIMIT 10 OFFSET 99995"), 5.0, scan);
    assert_estimate(at("SELECT * FROM users WHERE age = 30 LIMIT 2"), 2.0, 40.0);
    // A sort, and a grouping, read every row first.
    assert_estimate(at("SELECT * FROM users ORDER BY city LIMIT 10"), 10.0, scan);
    assert_estimate(at("SELECT age FROM users GROUP BY age LIMIT 5"), 5.0, scan);
    // The order's index, read whole, in place of a scan.
    assert_estimate(
        at("SELECT * FROM users ORDER BY age LIMIT 10"),
        10.0,
        100_100.0,
    );
}

/// Section 5's join: the rows `Problem::costed` reaches after its last table and its
/// cost, and each step's; the plan's section 8 example, 100,000 users and 50,000 orders.
#[test]
fn a_join() {
    let (_c, _magoi, tx) = tables("sql_estimates_join");
    let text = "SELECT * FROM users u JOIN orders o ON o.user_id = u.id WHERE u.age = 30";
    let Node::Join {
        steps, estimate, ..
    } = estimated(&tx, text, &lengths(&[100_000, 50_000]))
    else {
        panic!("not a join");
    };
    assert_estimate(estimate.estimate(), 5.0, 1_250.0);
    let first = steps[0].estimate;
    assert_eq!(
        (first.outer, first.read, first.kept, first.cost, first.each),
        (1.0, 10.0, 10.0, 200.0, false)
    );
    // An order's user is one of 100,000: half a row a lookup.
    let second = steps[1].estimate;
    assert_eq!(
        (
            second.outer,
            second.read,
            second.kept,
            second.cost,
            second.each
        ),
        (10.0, 0.5, 0.5, 1_050.0, true)
    );
    // The reads a test gives are costed as given.
    let lookups = Choices {
        order: LoopOrder::Given(vec![1, 0]),
        reads: Reads::Lookups,
        lengths: Some(vec![100_000, 50_000]),
        ..Choices::default()
    };
    let Node::Join { steps, .. } = estimated(&tx, text, &lookups) else {
        panic!("not a join");
    };
    // `orders` scanned first, `users` looked up by its key for each of 50,000.
    let (first, second) = (steps[0].estimate, steps[1].estimate);
    assert_eq!((first.read, first.cost), (50_000.0, 50_000.0));
    assert_eq!(
        (second.outer, second.read, second.word, second.each),
        (50_000.0, 1.0, Word::Unique, true)
    );
    assert_eq!(second.cost, 50_000.0 * (SEARCH + BY_ID));
}

/// Section 5's compounds, on tables of their real lengths: the sum of the arms' rows and
/// costs, a plain `UNION`'s too, then its `LIMIT`, its cost cut where no sort key orders
/// it.
#[test]
fn compounds() {
    let (_c, _magoi, tx) = tables("sql_estimates_union");
    let at = |text: &str| estimate::of(&estimated(&tx, text, &Choices::default()));
    assert_estimate(
        at("SELECT id FROM p UNION ALL SELECT id FROM q"),
        10.0,
        10.0,
    );
    assert_estimate(at("SELECT id FROM p UNION SELECT id FROM q"), 10.0, 10.0);
    assert_estimate(
        at("SELECT id FROM p UNION ALL SELECT id FROM q LIMIT 3"),
        3.0,
        3.0,
    );
    assert_estimate(
        at("SELECT id FROM p UNION SELECT id FROM q ORDER BY id LIMIT 3 OFFSET 1"),
        3.0,
        10.0,
    );
    assert_estimate(
        at("SELECT id FROM p WHERE id = 1 UNION ALL SELECT count(*) FROM q"),
        2.0,
        // A search priced by the table's length (`docs/sql-heuristics-plan.md`, section 5).
        // A slot read (`docs/sql-new-reads-plan.md`, section 2), no row by id (`id` from the
        // key's entry alone, section 14), and the count of `q` from its index's length, 1
        // (section 9).
        SEARCH_BY_LENGTH.at(4.0) + SLOT + 1.0,
    );
}

/// Section 5's cut of a block that stops early: under `EXISTS` a block that gives its rows
/// as it reads them costs the share of them it needs, one; a correlated quantified
/// comparison its whole cost; a grouping under `EXISTS` its whole cost.
#[test]
fn a_block_that_stops_early() {
    let (_c, _magoi, tx) = tables("sql_estimates_cut");
    // The subquery's block: 6 rows, a quarter kept.
    let subquery = |text: &str| {
        let Node::Query {
            filter: Some(filter),
            ..
        } = create(&tx, text)
        else {
            panic!("no filter: {text}");
        };
        let subquery = match &filter {
            crate::sql::expr::Bound::Quantified { rest, .. } => &rest.subquery,
            other => super::support::subquery_of(other),
        };
        estimate::of(&subquery.node)
    };
    assert_estimate(
        subquery("SELECT * FROM p WHERE EXISTS (SELECT 1 FROM q WHERE q.v > 3)"),
        1.5,
        4.0,
    );
    assert_estimate(
        subquery("SELECT * FROM p WHERE p.v > ALL (SELECT v FROM q WHERE q.v > p.id)"),
        1.5,
        6.0,
    );
    assert_estimate(
        subquery("SELECT * FROM p WHERE EXISTS (SELECT v FROM q GROUP BY v)"),
        1.0,
        6.0,
    );
    // A select item `EXISTS` never evaluates costs nothing: the scan of `q`, cut to a
    // sixth, and none of the item's runs.
    assert_estimate(
        subquery(
            "SELECT * FROM p WHERE EXISTS \
             (SELECT (SELECT count(*) FROM p p2 WHERE p2.v = q.v) FROM q)",
        ),
        6.0,
        1.0,
    );
}

/// The plan of `text`, as `create_plan` makes it.
fn create(tx: &Tx<Sim>, text: &str) -> Node {
    // Under `Rewrites::Merges`: a correlated subquery estimated as run for each row
    // (`docs/sql-subquery-joins-plan.md`, section 18).
    let prepared = sql::prepare(text).unwrap();
    let merges = Choices {
        rewrites: crate::sql::plan::Rewrites::Merges,
        ..Choices::default()
    };
    sql::create_plan_with(tx, &prepared, &Params::new(), &merges)
        .unwrap()
        .0
}

/// Section 3: a statement's own block of one table reads nothing and is not estimated; its
/// subquery's block reads its length and is; under `EXPLAIN ESTIMATE` every block is; the
/// reference, and an order and reads given with no lengths, are never estimated and read
/// no length.
#[test]
fn which_blocks_are_estimated() {
    let (_c, _magoi, tx) = tables("sql_estimates_which");
    note::lengths();
    let plan = create(&tx, "SELECT * FROM p WHERE v = 1");
    assert_eq!(note::lengths(), 0);
    assert!(estimate::of(&plan).is_none());
    assert!(matches!(&plan, Node::Query { estimate, .. } if estimate.gathered().rows.is_nan()));
    let text = "SELECT * FROM p WHERE v IN (SELECT v FROM q)";
    let plan = create(&tx, text);
    assert_eq!(note::lengths(), 1);
    assert!(estimate::of(&plan).is_none());
    let Node::Query {
        filter: Some(filter),
        ..
    } = &plan
    else {
        panic!("{plan:?}");
    };
    let inner = &super::support::subquery_of(filter).node;
    assert_estimate(estimate::of(inner), 6.0, 6.0);
    let plan = estimated(&tx, text, &Choices::default());
    assert_eq!(note::lengths(), 2);
    assert!(!estimate::of(&plan).is_none());
    // The reference.
    let reference = Choices {
        reads: Reads::Held,
        ..Choices::default()
    };
    let plan = estimated(&tx, text, &reference);
    assert_eq!(note::lengths(), 0);
    assert!(estimate::of(&plan).is_none());
    // An order and reads given, with no lengths.
    let given = Choices {
        order: LoopOrder::Given(vec![0, 1]),
        reads: Reads::Lookups,
        lengths: None,
        ..Choices::default()
    };
    let plan = estimated(&tx, "SELECT * FROM p JOIN q ON q.id = p.id", &given);
    assert_eq!(note::lengths(), 0);
    assert!(estimate::of(&plan).is_none());
    // A join is estimated where its lengths are read.
    let plan = estimated(
        &tx,
        "SELECT * FROM p JOIN q ON q.id = p.id",
        &Choices::default(),
    );
    assert_eq!(note::lengths(), 2);
    assert!(!estimate::of(&plan).is_none());
}

/// Section 5: an estimate equals any other, so that two plans that read alike are equal
/// whatever their numbers, and a plan its clone; its `Debug` form is its node's last field.
#[test]
fn an_estimate_equals_any_other() {
    let (_c, _magoi, tx) = tables("sql_estimates_equal");
    let a = Estimate {
        rows: 1.0,
        cost: 2.0,
        values: 1.0,
        once: 0.0,
        whole: 0.0,
    };
    let b = Estimate {
        rows: 3.0,
        cost: 4.0,
        values: 2.0,
        once: 1.0,
        whole: 0.0,
    };
    assert_eq!(a, b);
    assert_eq!(a, Estimate::NONE);
    let text = "SELECT * FROM users WHERE age = 30";
    let small = estimated(&tx, text, &lengths(&[10]));
    let large = estimated(&tx, text, &lengths(&[100_000]));
    assert_eq!(small, large);
    assert_ne!(format!("{small:?}"), format!("{large:?}"));
    assert_eq!(small.clone(), small);
    assert!(
        format!("{large:?}").ends_with(
            "estimate: Note(Gathered { rows: 10.0, word: Guessed }, \
             Estimate { rows: 10.0, cost: 200.0, values: 10.0, once: 0.0 }) }"
        ),
        "{large:?}"
    );
    assert!(format!("{:?}", create(&tx, text)).ends_with("estimate: NONE }"));
}

/// The lines of `EXPLAIN ESTIMATE <text>` under `choices`, and of `EXPLAIN <text>`, which
/// are the same less the `estimate:` lines.
fn explained(tx: &Tx<Sim>, text: &str, choices: &Choices) -> Vec<String> {
    let lines = |prefix: &str| {
        let plan = plan_with(tx, &format!("{prefix} {text}"), choices);
        super::support::check_text(&plan);
        plan.to_string()
            .lines()
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    let with = lines("EXPLAIN ESTIMATE");
    let without = lines("EXPLAIN");
    let kept: Vec<String> = (with.iter())
        .filter(|l| !l.trim_start().starts_with("estimate: "))
        .cloned()
        .collect();
    assert_eq!(kept, without, "{text}");
    assert!(!without.iter().any(|l| l.contains("estimate")), "{text}");
    with
}

/// Section 8: every line whole, for a statement of each kind of node, and `EXPLAIN` of the
/// same statements without the `estimate:` lines.
#[test]
fn explain_estimate_lines() {
    let (_c, _magoi, tx) = tables("sql_estimates_lines");
    let given = lengths(&[100_000, 50_000]);
    assert_eq!(
        explained(
            &tx,
            "SELECT * FROM users u JOIN orders o ON o.user_id = u.id WHERE u.age = 30",
            &given
        ),
        [
            "join",
            "  search users AS u",
            "    index users_age: age = 30",
            "    ids: sorted",
            "    estimate: 10 rows read (guessed), 10 kept, cost 200",
            "  lookup orders AS o",
            "    index orders_user, for each outer row: user_id = u.id",
            "    estimate: for 10 outer rows, 1 rows read each (guessed), 1 kept, cost 1050",
            "  estimate: 5 rows, cost 1250",
            "output: id INTEGER = u.id, name TEXT = u.name, age INTEGER = u.age, \
             city TEXT = u.city, k INTEGER = u.k, id INTEGER = o.id, \
             user_id INTEGER = o.user_id, total INTEGER = o.total, at INTEGER = o.at",
        ]
    );
    // Held past nothing: `orders` read once, tried against each outer row.
    assert_eq!(
        explained(
            &tx,
            "SELECT u.id FROM users u CROSS JOIN orders o WHERE o.total = u.k + 0",
            &lengths(&[10, 20])
        ),
        [
            "join",
            "  scan users AS u",
            "    estimate: 10 rows read (guessed), 10 kept, cost 10",
            "  hold orders AS o",
            "    joining: o.total = u.k + 0",
            "    estimate: for 10 outer rows, 20 rows held (guessed), 10 kept, cost 80",
            "  estimate: 100 rows, cost 90",
            "output: id INTEGER = u.id",
        ]
    );
    assert_eq!(
        explained(
            &tx,
            "SELECT id FROM users WHERE id = 5",
            &lengths(&[100_000])
        ),
        [
            "search users",
            "  index users_pkey: id = 5",
            "  estimate: 1 rows read (unique), 1 kept, cost 110",
            "output: id INTEGER = id",
        ]
    );
    assert_eq!(
        explained(
            &tx,
            "SELECT age, count(*) FROM users GROUP BY age",
            &lengths(&[100_000])
        ),
        [
            "group by age",
            "  aggregates: count(*)",
            "  scan users",
            "    estimate: 100000 rows read (guessed), 10000 kept, cost 100000",
            "output: age INTEGER = age, \"count(*)\" INTEGER = count(*)",
        ]
    );
    // Real lengths from here: `p` 4 rows, `q` 6.
    let real = Choices::default();
    assert_eq!(
        explained(
            &tx,
            "SELECT id FROM p UNION SELECT id FROM q LIMIT 3",
            &real
        ),
        [
            "limit 3",
            "  union, arms 1 to 2 given once",
            "    arm 1",
            "      scan p",
            "        columns: id",
            "        estimate: 4 rows read (guessed), 4 kept, cost 4",
            "      output: id INTEGER = id",
            "    arm 2",
            "      scan q",
            "        columns: id",
            "        estimate: 6 rows read (guessed), 6 kept, cost 6",
            "      output: id INTEGER = id",
            "    estimate: 3 rows, cost 3",
            "output: id INTEGER",
        ]
    );
    assert_eq!(
        explained(
            &tx,
            "SELECT p.v, t.n FROM p JOIN (SELECT v, count(*) AS n FROM q GROUP BY v) t \
             ON t.v = p.v",
            &real
        ),
        [
            "join",
            "  scan p",
            "    columns: v",
            "    estimate: 4 rows read (guessed), 4 kept, cost 4",
            "  hold (subquery 0) AS t",
            "    subquery 0, in FROM, run once and held",
            "      group by v",
            "        aggregates: count(*)",
            "        scan q",
            "          columns: v",
            "          estimate: 6 rows read (guessed), 1 kept, cost 6",
            "      output: v INTEGER = v, n INTEGER = count(*)",
            "    keyed by: t.v = p.v",
            "    joining: t.v = p.v",
            "    estimate: for 4 outer rows, 1 rows held and keyed (guessed), 1 kept, cost 3",
            // The loops' 7, and the subquery's run, its scan of `q`, once.
            "  estimate: 4 rows, cost 13",
            "output: v INTEGER = p.v, n INTEGER = t.n",
        ]
    );
    assert_eq!(
        explained(
            &tx,
            "SELECT id FROM p WHERE EXISTS (SELECT 1 FROM q WHERE q.v > p.v)",
            &real
        ),
        [
            "scan p",
            "  filter: EXISTS (subquery 0)",
            "    subquery 0, run for each row",
            "      scan q",
            "        columns: v",
            "        filter: v > outer(v)",
            "        estimate: 6 rows read (guessed), 2 kept, cost 4",
            "  estimate: 4 rows read (guessed), 2 kept, cost 20",
            "output: id INTEGER = id",
        ]
    );
    assert_eq!(
        explained(&tx, "UPDATE q SET v = v + 1 WHERE id > 2", &real),
        [
            "update q",
            "  set: v = v + 1",
            "  search q",
            "    index q_pkey: id > 2",
            "    columns: v",
            "    estimate: 2 rows read (guessed), 2 kept, cost 18",
        ]
    );
    assert_eq!(
        explained(&tx, "DELETE FROM q WHERE v = 3 LIMIT 1", &real),
        [
            "delete from q",
            "  limit 1",
            "    scan q",
            "      columns: v",
            "      filter: v = 3",
            "      estimate: 6 rows read (guessed), 1 kept, cost 1",
        ]
    );
    assert_eq!(
        explained(&tx, "INSERT INTO p (id, v) SELECT id + 10, v FROM q", &real),
        [
            "insert into p",
            "  columns: id = #1, v = #2",
            "  scan q",
            "    estimate: 6 rows read (guessed), 6 kept, cost 6",
            "  output: \"id + 10\" INTEGER = id + 10, v INTEGER = v",
        ]
    );
    assert_eq!(
        explained(&tx, "CREATE TABLE r (id INTEGER PRIMARY KEY)", &real),
        [
            "create table r",
            "  column: id INTEGER NOT NULL",
            "  index: r_pkey PRIMARY KEY (id)"
        ]
    );
}

/// The `EXPLAIN ESTIMATE` example of `docs/client/sql.md` section 4 ("`EXPLAIN ESTIMATE`"),
/// on `explain_estimate_lines`' lengths but priced as by default: a test's lengths take
/// `Tuning::NONE` and `NewReads::NONE`, so both are given here. A change of the default prices
/// that moves these numbers updates the guide's example with them.
#[test]
fn the_guides_example_priced_by_default() {
    use crate::sql::plan::NewReads;
    let (_c, _magoi, tx) = tables("sql_estimates_guides_example");
    let choices = Choices {
        lengths: Some(vec![100_000, 50_000]),
        tuning: Some(Tuning::ALL),
        new_reads: Some(NewReads::ALL),
        ..Choices::default()
    };
    let lines = explained(
        &tx,
        "SELECT * FROM users u JOIN orders o ON o.user_id = u.id WHERE u.age = 30",
        &choices,
    );
    assert_eq!(
        lines[..9],
        [
            "join",
            "  search users AS u",
            "    index users_age: age = 30",
            "    ids: sorted",
            "    estimate: 10 rows read (guessed), 10 kept, cost 176",
            "  lookup orders AS o",
            "    index orders_user, for each outer row: user_id = u.id",
            "    estimate: for 10 outer rows, 1 rows read each (guessed), 1 kept, cost 588",
            "  estimate: 5 rows, cost 764",
        ]
    );
}

/// Section 8: `EXPLAIN ESTIMATE` through `execute` gives the lines as rows of `plan`,
/// and runs nothing: no row read by id or walked, no subquery run, nothing written.
#[test]
fn explain_estimate_runs_nothing() {
    let (_c, _magoi, mut tx) = tables("sql_estimates_run");
    note::take();
    note::runs();
    let text = "EXPLAIN ESTIMATE SELECT id FROM p WHERE v > (SELECT max(v) FROM q) \
                AND EXISTS (SELECT 1 FROM q WHERE q.id = p.id)";
    let rows = query(&mut tx, text);
    assert!(
        rows.iter()
            .any(|r| matches!(&r[0], Value::Text(t) if t.contains("estimate: "))),
        "{rows:?}"
    );
    let plan = plan_with(&tx, text, &Choices::default()).to_string();
    let lines: Vec<Vec<Value>> = plan.lines().map(|l| vec![Value::text(l)]).collect();
    assert_eq!(rows, lines);
    assert_eq!(note::take(), (0, 0));
    assert_eq!(note::runs(), 0);
    run(&mut tx, "EXPLAIN ESTIMATE DELETE FROM q").unwrap();
    assert_eq!(
        query(&mut tx, "SELECT count(*) FROM q"),
        [[Value::Integer(6)]]
    );
}

/// Section 6: a subquery in `FROM` that stays is as long as its estimate's rows, rounded
/// up: a grouping by its keys' values, a `DISTINCT`, a `LIMIT`, a compound's sum, a
/// grouping with no key one row, and one with a condition carried in by what it then reads.
#[test]
fn a_subquery_in_from_sized_by_its_estimate() {
    use crate::sql::plan::numbers::gather_tx as gather;
    let (_c, _magoi, mut tx) = tables("sql_estimates_from");
    run(
        &mut tx,
        "CREATE TABLE big (id INTEGER PRIMARY KEY, g INTEGER)",
    )
    .unwrap();
    run(&mut tx, "CREATE INDEX big_g ON big (g)").unwrap();
    let rows: Vec<String> = (1..=200).map(|i| format!("({i}, {})", i % 20)).collect();
    run(
        &mut tx,
        &format!("INSERT INTO big VALUES {}", rows.join(", ")),
    )
    .unwrap();
    for (derived, length) in [
        // 200 rows, `g` taken to have 20 values.
        ("SELECT g, count(*) AS n FROM big GROUP BY g", 20),
        ("SELECT DISTINCT g FROM big", 20),
        ("SELECT id FROM big LIMIT 7", 7),
        ("SELECT id FROM p UNION ALL SELECT id FROM q", 10),
        ("SELECT count(*) AS n FROM big", 1),
        // `g = 3` reads a twentieth of the rows: 10, no more than the 20 groups.
        (
            "SELECT g, count(*) AS n FROM big WHERE g = 3 GROUP BY g",
            10,
        ),
    ] {
        let text = format!("SELECT * FROM ({derived}) t");
        let Node::Query { source, .. } = create(&tx, &text) else {
            panic!("{text}");
        };
        assert_eq!(gather(&tx, &[source]).unwrap().lengths, [length], "{text}");
    }
    // A condition carried in sizes it too: the same 10 rows.
    let text = "SELECT * FROM (SELECT g, count(*) AS n FROM big GROUP BY g) t \
                JOIN p ON p.v = t.n WHERE t.g = 3";
    let Node::Join { steps, .. } = create(&tx, text) else {
        panic!("{text}");
    };
    let derived = (steps.iter())
        .map(|s| s.source.clone())
        .find(|s| s.name() == "t")
        .expect("the subquery");
    assert_eq!(gather(&tx, &[derived]).unwrap().lengths, [10], "{text}");
}

/// Section 6: a set is weighed as an `IN` of as many values as its subquery's first column
/// is estimated to hold, and its made read costed as that many ranges; a row set by its
/// rows. When the read opens, the rule of the set reads the set's real size.
#[test]
fn a_set_sized_by_its_estimate() {
    let (_c, _magoi, mut tx) = tables("sql_estimates_set");
    run(
        &mut tx,
        "CREATE TABLE big (id INTEGER PRIMARY KEY, g INTEGER)",
    )
    .unwrap();
    let rows: Vec<String> = (1..=200).map(|i| format!("({i}, {})", i % 20)).collect();
    run(
        &mut tx,
        &format!("INSERT INTO big VALUES {}", rows.join(", ")),
    )
    .unwrap();
    let given = lengths(&[100_000]);
    // `g` of 200 rows holds 20 values: a set of 20, read as 20 ranges of `users_pkey`; and
    // its subquery's scan of `big`, run once (section 7).
    let text = "SELECT * FROM users WHERE id IN (SELECT g FROM big)";
    let node = estimated(&tx, text, &given);
    assert!(
        matches!(
            &node,
            Node::Query {
                access: crate::sql::plan::Access::Made { .. },
                ..
            }
        ),
        "{node:?}"
    );
    let (read, block) = one(&node);
    assert_eq!((read.rows, read.word), (20.0, Word::Guessed));
    assert_estimate(block, 20.0, 20.0 * SEARCH + 20.0 * BY_ID + 200.0);
    // On a column of no index, the set's share alone: 20 of `k`'s 10,000 values.
    let text = "SELECT * FROM users WHERE k IN (SELECT g FROM big)";
    let (read, block) = one(&estimated(&tx, text, &given));
    assert_eq!(read.rows, 100_000.0);
    assert_estimate(block, 200.0, 100_200.0);
    // A row set by its rows, 200: as 200 ranges of `users_age`, 10 rows each.
    let text = "SELECT * FROM users WHERE (k, age) IN (SELECT id, g FROM big)";
    let (_, block) = one(&estimated(&tx, text, &given));
    assert_estimate(block, 2_000.0, 200.0 * SEARCH + 2_000.0 * BY_ID + 200.0);
    // The read opens: the set's real size, 20 values, decides by the rule of the set, and
    // `users` (4 rows) is scanned.
    note::take();
    let text = "SELECT id FROM users WHERE id IN (SELECT g FROM big) ORDER BY id";
    let rows = query(&mut tx, text);
    let ids =
        |r: &[i64]| -> Vec<Vec<Value>> { r.iter().map(|&i| vec![Value::Integer(i)]).collect() };
    assert_eq!(rows, ids(&[1, 2, 3, 4]));
    let (by_id, walked) = note::take();
    assert_eq!((by_id, walked), (0, 200 + 4));
}

/// `a` and `b` of the lengths given, and `w` of 200 real rows whose `g` has 20 values, no
/// index on it: `EXISTS (SELECT 1 FROM w WHERE w.g = <outer>)` scans 200 rows to keep 10,
/// and stops a tenth of the way, a run costing 20.
fn costed_tables(name: &str) -> (impl Sized, impl Sized, Tx<Sim>) {
    let (c, engine, db) = setup_tables(name);
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE a (id INTEGER PRIMARY KEY, x INTEGER, v INTEGER)",
        "CREATE INDEX a_x ON a (x)",
        "CREATE TABLE b (id INTEGER PRIMARY KEY, x INTEGER, k INTEGER)",
        "CREATE TABLE w (id INTEGER PRIMARY KEY, g INTEGER)",
    ] {
        run(&mut tx, text).unwrap();
    }
    let rows: Vec<String> = (1..=200).map(|i| format!("({i}, {})", i % 20)).collect();
    run(
        &mut tx,
        &format!("INSERT INTO w VALUES {}", rows.join(", ")),
    )
    .unwrap();
    (c, engine, tx)
}

/// The estimate's cost of the loops of `text` in `order` (`note::estimates`), by `a` of
/// 1,000 rows and `b` of 10, or the lengths in `lengths`.
fn loops_cost(tx: &Tx<Sim>, text: &str, order: &[usize], lengths: &[u64]) -> f64 {
    let choices = Choices {
        order: LoopOrder::Given(order.to_vec()),
        reads: Reads::Chosen,
        lengths: Some(lengths.to_vec()),
        rewrites: crate::sql::plan::Rewrites::Conditions,
        ..Choices::default()
    };
    note::estimates();
    plan_with(tx, text, &choices);
    let estimates = note::estimates();
    assert_eq!(estimates.len(), 1, "{text}");
    estimates[0]
}

/// Section 7's table, each row by the estimate's cost of the loops: a conjunct that runs a
/// correlated subquery costs a run for each row that reaches it.
#[test]
fn what_a_subquery_costs_where_it_is_evaluated() {
    let (_c, _magoi, tx) = costed_tables("sql_estimates_costs");
    let exists = "EXISTS (SELECT 1 FROM w WHERE w.g = a.v)";
    let run = 20.0;
    // The filter of a first table: a's 1,000 rows each; `b` held after the half kept.
    let text = format!("SELECT * FROM a, b WHERE {exists}");
    let held = 10.0 + 0.3 * 10.0 * 500.0;
    assert_eq!(
        loops_cost(&tx, &text, &[0, 1], &[1_000, 10]),
        1_000.0 + 1_000.0 * run + held
    );
    // The filter of a held table, evaluated once, when it is held.
    let text = format!("SELECT * FROM b, a WHERE {exists}");
    assert_eq!(
        loops_cost(&tx, &text, &[0, 1], &[10, 1_000]),
        10.0 + (1_000.0 + 1_000.0 * run) + 0.3 * 500.0 * 10.0
    );
    // The filter of a looked-up table: its rows for each outer row, 10 of `a` for each of
    // `b`'s 10.
    let text = format!("SELECT * FROM b JOIN a ON a.x = b.x WHERE {exists}");
    let lookup = SEARCH + 10.0 * BY_ID;
    assert_eq!(
        loops_cost(&tx, &text, &[0, 1], &[10, 1_000]),
        10.0 + 10.0 * (lookup + 10.0 * run)
    );
    // A joining conjunct: each pair, the rows the held table gives for each outer row. Its
    // run keeps half of `w`, `w.g` against a sum, and stops at once: 2.
    let text = "SELECT * FROM a, b WHERE EXISTS (SELECT 1 FROM w WHERE w.g = a.v + b.id)";
    assert_eq!(
        loops_cost(&tx, text, &[0, 1], &[1_000, 10]),
        1_000.0 + (10.0 + 0.3 * 10.0 * 1_000.0) + 10.0 * 1_000.0 * 2.0
    );
    // A fill's `before`: the rows that reach the group.
    let text = format!("SELECT * FROM a LEFT JOIN b ON b.x = a.x AND {exists}");
    assert_eq!(
        loops_cost(&tx, &text, &[0, 1], &[1_000, 10]),
        1_000.0 + 1_000.0 * run + (10.0 + 0.3 * 10.0 * 1_000.0)
    );
    // A fill's `after`: the rows that leave it, never fewer than reached it.
    let text = "SELECT * FROM a LEFT JOIN b ON b.x = a.x \
                WHERE EXISTS (SELECT 1 FROM w WHERE w.g = b.k)";
    assert_eq!(
        loops_cost(&tx, text, &[0, 1], &[1_000, 10]),
        1_000.0 + (10.0 + 0.3 * 10.0 * 1_000.0) + 1_000.0 * run
    );
    // A conjunct is paid for by the rows the conjuncts before it keep: after `a.v = 3`,
    // a tenth of a hundredth of `a`'s rows.
    let text = format!("SELECT * FROM a, b WHERE a.v = 3 AND {exists}");
    let kept = 1_000.0 / 100.0;
    assert_eq!(
        loops_cost(&tx, &text, &[0, 1], &[1_000, 10]),
        1_000.0 + kept * run + (10.0 + 0.3 * 10.0 * kept * 0.5)
    );
    // An uncorrelated one costs nothing here: its run is the block's, once.
    let text = "SELECT * FROM a, b WHERE EXISTS (SELECT 1 FROM w WHERE w.g = 3)";
    assert_eq!(
        loops_cost(&tx, text, &[0, 1], &[1_000, 10]),
        1_000.0 + (10.0 + 0.3 * 10.0 * 500.0)
    );
}

/// Section 7: the order of the loops moves for a correlated subquery, which an order that
/// brings fewer rows to it pays less for, and not for an uncorrelated one; one in a select
/// item costs a run for each row given, in the block's estimate.
#[test]
fn an_order_chosen_with_a_subquery_in_mind() {
    let (_c, _magoi, tx) = costed_tables("sql_estimates_order");
    let names = |text: &str| -> Vec<String> {
        let Node::Join { steps, .. } = plan_with(&tx, text, &lengths(&[300, 10])).0 else {
            panic!("not a join: {text}");
        };
        steps.iter().map(|s| s.source.name().to_string()).collect()
    };
    // `a` first costs 6,760 with the run, 760 without; `b` first and `a` looked up 4,010,
    // and 1,010 without: the run decides.
    let correlated =
        "SELECT * FROM a JOIN b ON b.x = a.x WHERE EXISTS (SELECT 1 FROM w WHERE w.g = a.v)";
    assert_eq!(names(correlated), ["b", "a"]);
    let uncorrelated =
        "SELECT * FROM a JOIN b ON b.x = a.x WHERE EXISTS (SELECT 1 FROM w WHERE w.g = 3)";
    assert_eq!(names(uncorrelated), ["a", "b"]);
    // The uncorrelated run is in the block's estimate, once: 760 and 20.
    let Node::Join { estimate, .. } = estimated(&tx, uncorrelated, &lengths(&[300, 10])) else {
        panic!("not a join");
    };
    assert_eq!(estimate.estimate().cost, 760.0 + 20.0);
    // A select item that runs a correlated subquery: a run for each row given, a
    // `count(*)` over a scan of `w`, 200, for each of `a`'s 1,000.
    let text = "SELECT (SELECT count(*) FROM w WHERE w.g = a.v) FROM a";
    let (_, block) = one(&estimated(&tx, text, &lengths(&[1_000])));
    assert_estimate(block, 1_000.0, 1_000.0 + 1_000.0 * 200.0);
    // With a `LIMIT`, for the window's rows alone.
    let text = "SELECT (SELECT count(*) FROM w WHERE w.g = a.v) FROM a LIMIT 3";
    let (_, block) = one(&estimated(&tx, text, &lengths(&[1_000])));
    assert_estimate(block, 3.0, 3.0 + 3.0 * 200.0);
}

/// The review of the build: a scan the order's index takes the place of costs that index
/// read whole and keeps what its filter costs; an `UPDATE`'s assignments are costed, a
/// correlated subquery for each row written and an uncorrelated one once; and a subquery
/// in `FROM` is not given the lengths a test gives the statement.
#[test]
fn what_the_review_found() {
    let (_c, _magoi, tx) = costed_tables("sql_estimates_review");
    let given = lengths(&[1_000]);
    // `a_x` read whole for the order: a search and 1,000 rows, the filter's run for each.
    let text = "SELECT * FROM a WHERE EXISTS (SELECT 1 FROM w WHERE w.g = a.v) ORDER BY x LIMIT 5";
    let node = estimated(&tx, text, &given);
    assert!(
        matches!(
            &node,
            Node::Query {
                access: crate::sql::plan::Access::Index { .. },
                ..
            }
        ),
        "{node:?}"
    );
    assert_estimate(one(&node).1, 5.0, SEARCH + 1_000.0 + 1_000.0 * 20.0);
    let text = "DELETE FROM a WHERE EXISTS (SELECT 1 FROM w WHERE w.g = a.v) ORDER BY x LIMIT 2";
    let Node::Delete { estimate, .. } = estimated(&tx, text, &given) else {
        panic!("not a delete");
    };
    assert_estimate(estimate.estimate(), 2.0, SEARCH + 1_000.0 + 1_000.0 * 20.0);
    // `x = 3`: 10 rows by `a_x`; a `count(*)` over a scan of `w`, 200, for each.
    let read = SEARCH + 10.0 * BY_ID;
    let text = "UPDATE a SET v = (SELECT count(*) FROM w WHERE w.g = a.x) WHERE x = 3";
    let Node::Update { estimate, .. } = estimated(&tx, text, &given) else {
        panic!("not an update");
    };
    assert_estimate(estimate.estimate(), 10.0, read + 10.0 * 200.0);
    let text = "UPDATE a SET v = (SELECT max(g) FROM w) WHERE x = 3";
    let Node::Update { estimate, .. } = estimated(&tx, text, &given) else {
        panic!("not an update");
    };
    assert_estimate(estimate.estimate(), 10.0, read + 200.0);
    // The statement's lengths are its join's: `w`'s 200 rows give the subquery 20 groups,
    // not the 5 given for `t`.
    use crate::sql::plan::numbers::gather_tx as gather;
    let text = "SELECT * FROM (SELECT g, count(*) AS n FROM w GROUP BY g) t JOIN a ON a.v = t.n";
    let Node::Join { steps, .. } = plan_with(&tx, text, &lengths(&[5, 1_000])).0 else {
        panic!("not a join");
    };
    let derived = (steps.iter())
        .map(|s| s.source.clone())
        .find(|s| s.name() == "t")
        .expect("the subquery");
    assert_eq!(gather(&tx, &[derived]).unwrap().lengths, [20]);
}

/// A NaN in an `estimate:` line is a fault, refused in a debug build, so that every test
/// that writes a plan's text with its numbers finds one (the review of the build).
#[test]
#[cfg(debug_assertions)]
#[should_panic(expected = "an estimate's number")]
fn a_nan_in_an_estimate_line_is_refused() {
    let (_c, _magoi, tx) = costed_tables("sql_estimates_nan");
    let mut node = estimated(&tx, "SELECT * FROM a", &lengths(&[10]));
    if let Node::Query { estimate, .. } = &mut node {
        estimate.estimate_mut().expect("estimated").cost = f64::NAN;
    }
    crate::sql::explain::lines(&node, true);
}

/// The verification of the review's fixes: a compound's sort keys are costed, a run of a
/// correlated one for each row sorted and an uncorrelated one once; an uncorrelated
/// subquery inside a correlated one costs its run once, at any depth; and the lengths a
/// test gives leave the choices inside a subquery in `FROM` as they were, only its gather
/// reading its own.
#[test]
fn what_the_verification_found() {
    let (_c, _magoi, tx) = tables("sql_estimates_verification");
    let at = |text: &str, choices: &Choices| estimate::of(&estimated(&tx, text, choices));
    // `p`'s 4 rows and `q`'s 6, scanned: 10 rows sorted, each a run of a scan of `q`, 6.
    let keyed = "SELECT id AS r FROM p UNION ALL SELECT id FROM q \
                 ORDER BY (SELECT count(*) FROM q q2 WHERE q2.v = r)";
    let chosen = Choices::default();
    assert_estimate(at(keyed, &chosen), 10.0, 10.0 + 10.0 * 6.0);
    assert_estimate(
        at(&format!("{keyed} LIMIT 3"), &chosen),
        3.0,
        10.0 + 10.0 * 6.0,
    );
    // The count of `q` answered from its index's length, 1 (`docs/sql-new-reads-plan.md`,
    // section 9).
    let once = "SELECT id AS r FROM p UNION ALL SELECT id FROM q \
                ORDER BY r + (SELECT count(*) FROM q q2)";
    assert_estimate(at(once, &chosen), 10.0, 10.0 + 1.0);
    // Under `EXISTS`, where stage 1's rewrites alone leave the keys to `existing`: none of
    // their runs, and the arms cut to the one row needed.
    let conditions = Choices {
        rewrites: crate::sql::plan::Rewrites::Conditions,
        ..Choices::default()
    };
    let Node::Query {
        filter: Some(filter),
        ..
    } = plan_with(
        &tx,
        &format!("SELECT * FROM p WHERE EXISTS ({keyed})"),
        &conditions,
    )
    .0
    else {
        panic!("no filter");
    };
    let subquery = super::support::subquery_of(&filter);
    assert_estimate(estimate::of(&subquery.node), 10.0, 1.0);

    let (_c, _magoi, tx) = costed_tables("sql_estimates_verification_costs");
    let given = lengths(&[1_000]);
    // A select item running a correlated `count(*)` over a scan of `w`, 200, for each of
    // `a`'s 1,000 rows; the uncorrelated `max(g)` in it, a scan of `w` too, once.
    let text = "SELECT (SELECT count(*) + (SELECT max(g) FROM w) FROM w WHERE w.g = a.v) FROM a";
    let (_, block) = one(&estimated(&tx, text, &given));
    assert_estimate(block, 1_000.0, 1_000.0 + 1_000.0 * 200.0 + 200.0);
    // Two correlated levels down: the middle a scan of `w` a run, the outer two scans.
    let text = "SELECT (SELECT count(*) + (SELECT count(*) + (SELECT max(g) FROM w w3) \
                FROM w w2 WHERE w2.g = w.id) FROM w WHERE w.g = a.v) FROM a";
    let (_, block) = one(&estimated(&tx, text, &given));
    assert_estimate(block, 1_000.0, 1_000.0 + 1_000.0 * 400.0 + 200.0);

    // Order, reads and lengths given: the subquery in `FROM` estimated as before, by its
    // own length, `w`'s 200 rows in 20 groups.
    let text = "SELECT * FROM (SELECT g, count(*) AS n FROM w GROUP BY g) t JOIN a ON a.v = t.n";
    let all_given = Choices {
        order: LoopOrder::Given(vec![0, 1]),
        reads: Reads::Lookups,
        lengths: Some(vec![5, 1_000]),
        ..Choices::default()
    };
    let Node::Join { steps, .. } = plan_with(&tx, text, &all_given).0 else {
        panic!("not a join");
    };
    let derived = (steps.iter())
        .find_map(|s| match &s.source {
            crate::sql::plan::Source::Derived(d) => Some(estimate::of(&d.node)),
            _ => None,
        })
        .expect("the subquery");
    assert_eq!(derived.rows, 20.0, "{derived:?}");
    // A join inside, its order and reads given: its own lengths read, `w`'s 200 rows each
    // finding one by its key, not none.
    let text = "SELECT * FROM (SELECT w.g FROM w JOIN w w2 ON w2.id = w.g) t JOIN a ON a.v = t.g";
    let Node::Join { steps, .. } = plan_with(&tx, text, &all_given).0 else {
        panic!("not a join");
    };
    let derived = (steps.iter())
        .find_map(|s| match &s.source {
            crate::sql::plan::Source::Derived(d) => Some(estimate::of(&d.node)),
            _ => None,
        })
        .expect("the subquery");
    assert_eq!(derived.rows, 200.0, "{derived:?}");
    // A subquery in `FROM` inside a correlated one: the item's runs, each the scan of its
    // 20 groups held, and its own run once, a scan of `w` and the uncorrelated `max(g)`
    // inside it, another (the user's word after the verification: it was in no cost).
    let text = "SELECT (SELECT count(*) FROM (SELECT g FROM w WHERE g < (SELECT max(g) FROM w) \
                GROUP BY g) d WHERE d.g = a.v) FROM a";
    let node = estimated(&tx, text, &given);
    let Node::Query { output, .. } = &node else {
        panic!("not a query of one source");
    };
    let correlated = &super::support::subquery_of(&output[0].value).node;
    let Node::Query {
        source: crate::sql::plan::Source::Derived(d),
        ..
    } = correlated
    else {
        panic!("not a read of the subquery in FROM: {correlated:?}");
    };
    assert_estimate(estimate::of(&d.node), 20.0, 200.0 + 200.0);
    assert_estimate(estimate::of(correlated), 1.0, 20.0);
    assert_estimate(one(&node).1, 1_000.0, 1_000.0 + 1_000.0 * 20.0 + 400.0);
    // Lengths alone: a subquery in `FROM` inside one merged by none, as before.
    use crate::sql::exec::note::Rule;
    let text = "SELECT * FROM (SELECT * FROM (SELECT g FROM w) u) t JOIN a ON a.v = t.g";
    note::rules();
    plan_with(&tx, text, &lengths(&[5, 1_000]));
    assert_eq!(note::rules()[Rule::FromMerged as usize], 0);
}

/// A join of 110 tables of 1,000 rows each gives more rows than an `f64` holds: each
/// number is held to `estimate::MOST` where it is made, and every `estimate:` line is
/// written (the verification of the review's fixes: an infinity, refused by `number`).
#[test]
fn a_join_of_many_tables_holds_its_numbers() {
    let (_c, _magoi, mut tx) = costed_tables("sql_estimates_many");
    run(&mut tx, "CREATE TABLE n (v INTEGER)").unwrap();
    let from: Vec<String> = (1..=110).map(|i| format!("n n{i}")).collect();
    let text = format!("SELECT 1 FROM {}", from.join(", "));
    let Node::Join {
        estimate, steps, ..
    } = estimated(&tx, &text, &Choices::default())
    else {
        panic!("not a join");
    };
    assert_estimate(estimate.estimate(), estimate::MOST, estimate::MOST);
    assert_eq!(steps.last().expect("a step").estimate.outer, estimate::MOST);
    // As written, the last table's condition keeps none of its rows: no more than the most
    // reached it, so none leave, not an infinity's none, a NaN.
    let written = Choices {
        order: LoopOrder::Written,
        ..Choices::default()
    };
    let none = format!("{text} WHERE n110.v IN (SELECT id FROM b)");
    let Node::Join { estimate, .. } = estimated(&tx, &none, &written) else {
        panic!("not a join");
    };
    assert_eq!(estimate.estimate().rows, 0.0);
    for (text, choices) in [
        (text.clone(), Choices::default()),
        (format!("{text} LIMIT 1"), Choices::default()),
        (none, written),
    ] {
        let plan = plan_with(&tx, &format!("EXPLAIN ESTIMATE {text}"), &choices);
        super::support::check_text(&plan);
        let lines = plan.to_string();
        let numbers = (lines.lines())
            .filter(|l| l.trim_start().starts_with("estimate: "))
            .flat_map(|l| {
                l.split(|c: char| !c.is_ascii_digit())
                    .filter(|w| !w.is_empty())
            })
            .map(|w| w.parse::<u64>().expect("a whole number"));
        assert!(numbers.max() == Some(1_000_000_000_000_000_000), "{lines}");
    }
}

/// A NaN made in an estimate is refused where it is made, not taken for a block not
/// estimated, whose note it would have become unseen (the verification of the review's
/// fixes).
#[test]
#[cfg(debug_assertions)]
#[should_panic(expected = "an estimate's number")]
fn a_nan_made_in_an_estimate_is_refused() {
    let gathered = Gathered {
        rows: 10.0,
        word: Word::Guessed,
    };
    let made = Estimate {
        rows: f64::NAN,
        cost: 10.0,
        values: 10.0,
        once: 0.0,
        whole: 0.0,
    };
    estimate::Note::of(gathered, made);
}

/// A step's NaN, the same.
#[test]
#[cfg(debug_assertions)]
#[should_panic(expected = "an estimate's number")]
fn a_nan_made_in_a_step_is_refused() {
    let made = estimate::Stepped {
        cost: f64::NAN,
        outer: 1.0,
        read: 1.0,
        kept: 1.0,
        ..estimate::Stepped::NONE
    };
    made.sound();
}

/// A subquery in `FROM` is run once a statement and its rows held: its run is paid once,
/// by the block that reads it, and never cut, by a `LIMIT` or under `EXISTS`, nor is any
/// other run a block pays once (the user's word after the verification of the review's
/// fixes: it was in no cost).
#[test]
fn a_subquery_in_from_costs_its_run_once() {
    let (_c, _magoi, tx) = costed_tables("sql_estimates_from_run");
    let chosen = Choices::default();
    // `w`'s 200 rows scanned into 20 groups, 200; the block's scan of them, 20.
    let grouped = "(SELECT g, count(*) AS n FROM w GROUP BY g) t";
    let (gathered, block) = one(&estimated(
        &tx,
        &format!("SELECT * FROM {grouped}"),
        &chosen,
    ));
    assert_eq!(gathered.rows, 20.0);
    assert_estimate(block, 20.0, 20.0 + 200.0);
    assert_eq!(block.once, 200.0);
    // A `LIMIT` cuts the scan of the rows held, not their making.
    let text = format!("SELECT * FROM {grouped} LIMIT 1");
    assert_estimate(one(&estimated(&tx, &text, &chosen)).1, 1.0, 1.0 + 200.0);
    // A join: its loops, the 20 rows held and `a` of none, and the run.
    let text = format!("SELECT * FROM {grouped} JOIN a ON a.v = t.n");
    let Node::Join { estimate, .. } = estimated(&tx, &text, &chosen) else {
        panic!("not a join");
    };
    assert_estimate(estimate.estimate(), 0.0, 20.0 + 200.0);
    // Under an uncorrelated `EXISTS`: the run whole, and the scan cut to its first row.
    let text = format!("SELECT * FROM a WHERE EXISTS (SELECT 1 FROM {grouped})");
    let Node::Query {
        filter: Some(filter),
        ..
    } = create(&tx, &text)
    else {
        panic!("no filter");
    };
    let exists = estimate::of(&super::support::subquery_of(&filter).node);
    assert_estimate(exists, 20.0, 200.0 + 1.0);

    let (_c, _magoi, tx) = tables("sql_estimates_once_whole");
    // An uncorrelated subquery under `EXISTS`, a count of `p`'s rows from its index's length,
    // 1, whole (`docs/sql-new-reads-plan.md`, section 9): `q`'s scan of 6 keeps a quarter, 1.5
    // rows, cut to the one needed, 4.
    let text =
        "SELECT * FROM p WHERE EXISTS (SELECT 1 FROM q WHERE q.v > (SELECT count(*) FROM p))";
    let Node::Query {
        filter: Some(filter),
        ..
    } = create(&tx, text)
    else {
        panic!("no filter");
    };
    let exists = estimate::of(&super::support::subquery_of(&filter).node);
    assert_estimate(exists, 1.5, 4.0 + 1.0);
    // A compound's `LIMIT`: the first arm's run of the count of `q`, from its index's length,
    // 1, whole, and the rest of its arms' cost, 10 for 7 rows, cut to the one row wanted.
    let text = "SELECT id FROM p WHERE v > (SELECT count(*) FROM q) UNION ALL SELECT id FROM q \
                LIMIT 1";
    let compound = estimate::of(&estimated(&tx, text, &chosen));
    assert_estimate(compound, 1.0, 1.0 + 10.0 / 7.0);
    assert_eq!(compound.once, 1.0);
}

/// What the weighing of `docs/sql-subquery-joins-plan.md` costs a block (`sub::cost`,
/// section 10): the estimate `join::read` makes of it where no rule of stage 1 fires and
/// nothing is counted, a block of one table's `one`'s, and a correlated `EXISTS` as it is a
/// run for each row that reaches it.
#[test]
fn the_weighing_costs_a_block_as_the_planner_estimates_it() {
    use crate::sql::plan::block::Blocks;
    use crate::sql::plan::numbers::gather_tx;
    use crate::sql::plan::sub::cost;
    let (_c, _magoi, db) = setup_tables("sql_estimates_weighing");
    let mut tx = db.begin().unwrap();
    super::sub_joins::setup(&mut tx);
    for text in [
        "SELECT u.id, n.body FROM users u JOIN notes n ON n.user_id = u.id",
        "SELECT u.id FROM users u, orders o, notes n WHERE o.id = n.id AND u.name = n.body",
        "SELECT u.name FROM users u",
        "SELECT n.body FROM notes n WHERE n.user_id = 3",
    ] {
        let prepared = sql::prepare(&format!("EXPLAIN ESTIMATE {text}")).unwrap();
        let plan = sql::create_plan(&tx, &prepared, &Params::new()).unwrap();
        let planned = estimate::of(&plan.0).cost;
        let bound = crate::sql::plan::bound_of(&tx, &sql::prepare(text).unwrap()).unwrap();
        let Blocks::One(block) = bound.blocks else {
            panic!("{text}");
        };
        let numbers = gather_tx(&tx, &block.sources).unwrap();
        let weighed = cost(&block, &numbers, tx.db().collations());
        assert!(
            (weighed - planned).abs() < 1e-6,
            "{text}: {weighed} against {planned}"
        );
    }
    // A correlated `EXISTS` as it is: a run for each row that reaches it.
    let text = "SELECT u.name FROM users u WHERE EXISTS (SELECT 1 FROM notes n \
                WHERE n.user_id = u.id)";
    let prepared = sql::prepare(&format!("EXPLAIN ESTIMATE {text}")).unwrap();
    let merges = Choices {
        rewrites: crate::sql::plan::Rewrites::Merges,
        ..Choices::default()
    };
    let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &merges).unwrap();
    let Node::Query {
        filter: Some(filter),
        ..
    } = &plan.0
    else {
        panic!("{plan:?}");
    };
    let run = estimate::conjunct_cost(filter);
    assert!(run > 0.0);
    assert!(estimate::of(&plan.0).cost >= 3.0 * run, "{plan:?}");
}
