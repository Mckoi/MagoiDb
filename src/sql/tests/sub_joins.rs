//! Correlated subqueries made joins (`docs/sql-subquery-joins-plan.md`), by hand: the
//! switch and the choice (section 3); each form kept under `Weigh::Always`, by its plan's
//! text, against the reference's rows and `Rewrites::Merges`' at three factors, and beside
//! it each rule that turns one away, the plan then `Merges`' (section 4); the copy; the set
//! of each shape (sections 5 to 7); applied and undone (section 8); a set that would be a
//! product (rule 12); and conditions that can fail (section 11).

use super::support::{Sim, check_text, plan_with, query, rows_with, run, setup_tables};
use crate::model::tables::{Tx, Value};
use crate::sql::exec::WALK_FACTOR;
use crate::sql::exec::note::{self, RULES, Rule};
use crate::sql::plan::{Choices, InOrder, LoopOrder, NewReads, Reads, Rewrites, Weigh};

/// The tables of the plan's section 22: `users`, `orders` and `notes`, a NULL in
/// `notes.user_id` and in `users.age`, an index on `users.age` and on `orders (user_id,
/// at)`, none on `notes.user_id`; and `tags`, a TEXT column in `nocase` holding `a` and
/// `A`, a REAL column holding `-0.0` and `0.0`.
pub(super) fn setup(tx: &mut Tx<Sim>) {
    for statement in [
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, age INTEGER)",
        "CREATE INDEX users_age ON users (age)",
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER, at INTEGER, total REAL)",
        "CREATE INDEX orders_user ON orders (user_id, at)",
        "CREATE TABLE notes (id INTEGER PRIMARY KEY, user_id INTEGER, body TEXT)",
        "INSERT INTO users VALUES (1, 'ann', 30), (2, 'bob', NULL), (3, 'cy', 40)",
        "INSERT INTO orders VALUES (1, 1, 10, 5.0), (2, 1, 20, 7.5), (3, 3, 30, 1.0)",
        "INSERT INTO notes VALUES (1, 1, 'a'), (2, 3, 'b'), (3, NULL, 'c')",
    ] {
        run(tx, statement).unwrap_or_else(|e| panic!("{statement}: {e:?}"));
    }
}

/// [`setup`], and `tags`.
fn setup_tags(tx: &mut Tx<Sim>) {
    setup(tx);
    for statement in [
        "CREATE TABLE tags (id INTEGER PRIMARY KEY, name TEXT COLLATE nocase, score REAL, \
         k INTEGER)",
        "INSERT INTO tags VALUES (1, 'a', -0.0, 1), (2, 'A', 0.0, 1), (3, 'b', 2.0, 2), \
         (4, NULL, NULL, NULL), (5, 'c', 3.5, 3)",
    ] {
        run(tx, statement).unwrap_or_else(|e| panic!("{statement}: {e:?}"));
    }
}

/// The choices that make every candidate a join.
fn always() -> Choices {
    Choices {
        weigh: Some(Weigh::Always),
        ..Choices::default()
    }
}

/// The choices of a plan of before this plan.
fn merges() -> Choices {
    Choices {
        rewrites: Rewrites::Merges,
        ..Choices::default()
    }
}

/// `text`'s plan under `choices`, its text, and the rules that fired planning it.
fn planned(tx: &Tx<Sim>, text: &str, choices: &Choices) -> (String, [u64; RULES]) {
    note::rules();
    let plan = plan_with(tx, text, choices);
    let fired = note::rules();
    (check_text(&plan), fired)
}

/// How often the rules of a subquery made a join fired among `fired`: a set, an anti-join's
/// set and a grouping.
fn made(fired: &[u64; RULES]) -> [u64; 3] {
    [
        fired[Rule::SubSet as usize],
        fired[Rule::SubAnti as usize],
        fired[Rule::SubGrouped as usize],
    ]
}

/// `rows` sorted, as a set with each row as often.
fn sorted(mut rows: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    rows.sort_by_key(|r| format!("{r:?}"));
    rows
}

/// The rows of `text` as the reference gives them (every table scanned and held), and the
/// same under `Rewrites::Merges` and under `Weigh::Always`, the loops as written and as
/// chosen, at three factors, each as a set, or as the sequence where `sequence`; the rules
/// that fired planning it under `Always`.
#[track_caller]
fn same_rows(tx: &mut Tx<Sim>, text: &str, sequence: bool) -> (Vec<Vec<Value>>, [u64; 3]) {
    let reference = Choices {
        order: LoopOrder::Written,
        reads: Reads::Held,
        ..Choices::default()
    };
    let want = rows_with(tx, text, &reference, 0, u64::MAX).unwrap();
    let order = |order| Choices { order, ..always() };
    for choices in [merges(), order(LoopOrder::Written), always()] {
        for factor in [0, WALK_FACTOR, u64::MAX] {
            let got = rows_with(tx, text, &choices, factor, u64::MAX)
                .unwrap_or_else(|e| panic!("{text}: {choices:?}: {e:?}"));
            match sequence {
                true => assert_eq!(got, want, "{text}: {choices:?} at {factor}"),
                false => assert_eq!(
                    sorted(got),
                    sorted(want.clone()),
                    "{text}: {choices:?} at {factor}"
                ),
            }
        }
    }
    let (_, fired) = planned(tx, text, &always());
    (want, made(&fired))
}

/// Asserts `text` is no candidate: its plan under `Always` is `Merges`', and no rule fired.
#[track_caller]
fn stays(tx: &mut Tx<Sim>, text: &str) {
    let (got, fired) = planned(tx, text, &always());
    let (want, _) = planned(tx, text, &merges());
    assert_eq!(made(&fired), [0, 0, 0], "{text}\n{got}");
    assert_eq!(got, want, "{text}");
    same_rows(tx, text, false);
}

fn int(i: i64) -> Value {
    Value::Integer(i)
}

/// The switch (section 3): made a join by default (the rule, as step 5's gate decided it),
/// and by `Always`; not under `Never`, `Rewrites::Merges`, in the reference, or under an
/// order or lengths a test gives, unless it says which; a subquery's choices are settled.
#[test]
fn the_switch_and_the_choice() {
    let (_c, _magoi, db) = setup_tables("sql_sub_joins_switch");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let text =
        "SELECT u.name FROM users u WHERE EXISTS (SELECT 1 FROM notes n WHERE n.user_id = u.id)";
    let (default, fired) = planned(&tx, text, &Choices::default());
    assert_eq!(made(&fired), [1, 0, 0], "{default}");
    assert!(default.contains("in FROM, run once and held"), "{default}");
    let never = Choices {
        weigh: Some(Weigh::Never),
        ..Choices::default()
    };
    let (as_it_is, fired) = planned(&tx, text, &never);
    assert_eq!(made(&fired), [0, 0, 0]);
    assert_eq!(as_it_is, planned(&tx, text, &merges()).0);
    assert!(as_it_is.contains("run for each row"), "{as_it_is}");
    let (made_one, fired) = planned(&tx, text, &always());
    assert_eq!(made(&fired), [1, 0, 0], "{made_one}");
    assert!(
        made_one.contains("in FROM, run once and held"),
        "{made_one}"
    );
    let rule = Choices {
        weigh: Some(Weigh::Rule),
        ..Choices::default()
    };
    assert_eq!(made(&planned(&tx, text, &rule).1), [1, 0, 0]);
    for (choices, fires) in [
        (
            Choices {
                weigh: Some(Weigh::Always),
                rewrites: Rewrites::Merges,
                ..Choices::default()
            },
            false,
        ),
        (
            Choices {
                weigh: Some(Weigh::Always),
                reads: Reads::Held,
                ..Choices::default()
            },
            false,
        ),
        (
            Choices {
                order: LoopOrder::Written,
                ..Choices::default()
            },
            false,
        ),
        (
            Choices {
                lengths: Some(vec![1_000]),
                weigh: Some(Weigh::Rule),
                ..Choices::default()
            },
            true,
        ),
        (
            Choices {
                lengths: Some(vec![1_000]),
                ..Choices::default()
            },
            false,
        ),
        (
            Choices {
                order: LoopOrder::Given(vec![0]),
                weigh: Some(Weigh::Always),
                ..Choices::default()
            },
            true,
        ),
    ] {
        let fired = planned(&tx, text, &choices).1;
        assert_eq!(made(&fired)[0] > 0, fires, "{choices:?}");
        assert_eq!(choices.for_subqueries().weigh, Some(choices.weighed()));
    }
    let given = Choices {
        order: LoopOrder::Given(vec![0]),
        lengths: Some(vec![5]),
        weigh: Some(Weigh::Always),
        ..Choices::default()
    };
    assert_eq!(
        sorted(rows_with(&mut tx, text, &given, 0, u64::MAX).unwrap()),
        vec![vec![Value::text("ann")], vec![Value::text("cy")]]
    );
}

/// Each form of section 4 made a join (sections 5 to 7), by its plan's text, whole, and
/// against the reference's rows.
#[test]
fn each_form_made_a_join() {
    let (_c, _magoi, db) = setup_tables("sql_sub_joins_forms");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let cases: [(&str, &str, [u64; 3]); 5] = [
        (
            "SELECT u.name FROM users u WHERE EXISTS (SELECT 1 FROM notes n WHERE n.user_id = u.id)",
            "join
  scan users AS u
    columns: id, name
  hold (subquery 0) AS s0
    subquery 0, in FROM, run once and held
      distinct
        scan notes AS n
          columns: user_id
      output: user_id INTEGER = user_id
    keyed by: s0.user_id = u.id
    joining: s0.user_id = u.id
output: name TEXT = u.name",
            [1, 0, 0],
        ),
        (
            "SELECT u.name FROM users u WHERE NOT EXISTS (SELECT 1 FROM notes n \
             WHERE n.user_id = u.id)",
            "join
  scan users AS u
    columns: id, name
  fill with NULLs
    hold (subquery 0) AS s0
      subquery 0, in FROM, run once and held
        distinct
          scan notes AS n
            columns: user_id
        output: user_id INTEGER = user_id
      keyed by: s0.user_id = u.id
      joining: s0.user_id = u.id
    after: s0.user_id IS NULL
output: name TEXT = u.name",
            [0, 1, 0],
        ),
        (
            "SELECT u.name, (SELECT count(*) FROM notes n WHERE n.user_id = u.id) FROM users u",
            "join
  scan users AS u
    columns: id, name
  fill with NULLs
    hold (subquery 0) AS s0
      subquery 0, in FROM, run once and held
        group by user_id
          aggregates: count(*)
          scan notes AS n
            columns: user_id
        output: user_id INTEGER = user_id, count INTEGER = count(*)
      keyed by: s0.user_id = u.id
      joining: s0.user_id = u.id
output: name TEXT = u.name, \"(SELECT count(*) FROM notes n WHERE n.user_id = u.id)\" INTEGER = coalesce(s0.count, 0)",
            [0, 0, 1],
        ),
        (
            "SELECT u.name FROM users u WHERE u.age IN (SELECT o.at FROM orders o \
             WHERE o.id = u.id)",
            "join
  scan users AS u
  hold (subquery 0) AS s0
    subquery 0, in FROM, run once and held
      scan orders AS o
        columns: id, at
      output: at INTEGER = at, id INTEGER = id
    keyed by: s0.id = u.id AND s0.at = u.age
    joining: s0.id = u.id AND s0.at = u.age
output: name TEXT = u.name",
            [1, 0, 0],
        ),
        (
            "SELECT u.name FROM users u WHERE u.id NOT IN (SELECT n.user_id FROM notes n \
             WHERE n.id = u.id AND n.user_id IS NOT NULL)",
            "join
  scan users AS u
    columns: id, name
  fill with NULLs
    hold (subquery 0) AS s0
      subquery 0, in FROM, run once and held
        scan notes AS n
          columns: id, user_id
          filter: user_id IS NOT NULL
        output: user_id INTEGER = user_id, id INTEGER = id
      filter: s0.id = s0.user_id
      keyed by: s0.id = u.id AND s0.user_id = u.id
      joining: s0.id = u.id AND s0.user_id = u.id
    after: s0.id IS NULL
output: name TEXT = u.name",
            [0, 1, 0],
        ),
    ];
    for (text, want, fired) in cases {
        let (got, _) = planned(&tx, text, &always());
        assert_eq!(got, want, "{text}");
        assert_eq!(same_rows(&mut tx, text, false).1, fired, "{text}");
    }
    assert_eq!(
        sorted(query(
            &mut tx,
            "SELECT u.id, (SELECT count(*) FROM notes n WHERE n.user_id = u.id) FROM users u"
        )),
        vec![
            vec![int(1), int(1)],
            vec![int(2), int(0)],
            vec![int(3), int(1)]
        ]
    );
}

/// Each rule of section 4's tables that turns a subquery away, beside the shape it turns
/// away: the plan `Merges`', no rule fired.
#[test]
fn what_turns_a_subquery_away() {
    let (_c, _magoi, db) = setup_tables("sql_sub_joins_away");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    for text in [
        // A `NOT IN` whose item can be NULL: `cy`'s note names no user.
        "SELECT u.id FROM users u WHERE u.id NOT IN (SELECT n.user_id FROM notes n \
         WHERE n.id = u.id)",
        // Rule 2: uncorrelated.
        "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM notes n WHERE n.user_id = 1)",
        // Rule 3: a compound.
        "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM notes n WHERE n.user_id = u.id \
         UNION ALL SELECT 1 FROM orders o WHERE o.user_id = u.id)",
        // Rule 5: its number twice, an alias named twice.
        "SELECT u.id, (SELECT count(*) FROM notes n WHERE n.user_id = u.id) AS c \
         FROM users u ORDER BY c",
        // Rule 6: under `OR`, under `NOT` of `IN`'s operand an expression, a `NOT IN` of a
        // column that can be NULL, a quantified comparison, an `EXISTS` in an item.
        "SELECT u.id FROM users u WHERE u.id = 2 OR EXISTS (SELECT 1 FROM notes n \
         WHERE n.user_id = u.id)",
        "SELECT u.id FROM users u WHERE u.id + 1 IN (SELECT n.user_id FROM notes n \
         WHERE n.id = u.id)",
        "SELECT u.id FROM users u WHERE u.age NOT IN (SELECT o.at FROM orders o \
         WHERE o.user_id = u.id AND o.at IS NOT NULL)",
        "SELECT u.id FROM users u WHERE u.age > ANY (SELECT o.at FROM orders o \
         WHERE o.user_id = u.id)",
        "SELECT u.id, EXISTS (SELECT 1 FROM notes n WHERE n.user_id = u.id) FROM users u",
        // Rule 7: an alias's value captured.
        "SELECT u.id + 1 AS p FROM users u WHERE EXISTS (SELECT 1 FROM notes n \
         WHERE n.user_id = p)",
        // Rule 8: a captured value outside a correlating equality, or in no equality.
        "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM orders o \
         WHERE o.user_id = u.id AND o.at > u.age)",
        "SELECT u.id, (SELECT count(*) FROM notes n WHERE n.user_id < u.id) FROM users u",
        "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM notes n \
         WHERE n.user_id + 0 = u.id)",
        // Rule 9: a conjunct that can fail.
        "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM notes n \
         WHERE n.user_id = u.id AND n.id / 1 > 0)",
        // Rule 10: a window.
        "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM notes n \
         WHERE n.user_id = u.id LIMIT 1)",
        // Rule 12: two tables joined only through the captured value.
        "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM notes n, orders o \
         WHERE n.user_id = u.id AND o.user_id = u.id)",
        // Rule 13: a conjunct that can fail inside a group, after the subquery's table.
        "SELECT u.id FROM users u LEFT JOIN orders o ON o.user_id = u.id AND 10 / o.at > 0 \
         WHERE EXISTS (SELECT 1 FROM notes n WHERE n.user_id = u.id)",
        // An aggregate: grouped by a key, a `HAVING`, a `DISTINCT`, a bare column beside
        // the aggregate, an argument that can fail, an INTEGER `sum`, a `sum` of an
        // expression, no aggregate.
        "SELECT u.id, (SELECT count(*) FROM notes n WHERE n.user_id = u.id GROUP BY n.body) \
         FROM users u",
        "SELECT u.id, (SELECT count(*) FROM notes n WHERE n.user_id = u.id \
         HAVING count(*) > 0) FROM users u",
        "SELECT u.id, (SELECT max(n.id) + n.id FROM notes n WHERE n.user_id = u.id) \
         FROM users u",
        "SELECT u.id, (SELECT max(n.id / 1) FROM notes n WHERE n.user_id = u.id) FROM users u",
        "SELECT u.id, (SELECT sum(o.at) FROM orders o WHERE o.user_id = u.id) FROM users u",
        "SELECT u.id, (SELECT sum(o.total + 1.0) FROM orders o WHERE o.user_id = u.id) \
         FROM users u",
        "SELECT u.id, (SELECT n.id FROM notes n WHERE n.user_id = u.id) FROM users u",
        // A plain set's shapes: a grouping, a `DISTINCT` kept for its window.
        "SELECT u.id FROM users u WHERE u.id IN (SELECT n.user_id FROM notes n \
         WHERE n.id = u.id GROUP BY n.user_id)",
    ] {
        stays(&mut tx, text);
    }
    // Rule 14: one table with sort keys and a window, with `docs/sql-ordered-reads-plan.md`'s
    // section 13 off (`tests/in_order.rs` holds the rule as that section lifts it).
    let text = "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM notes n \
                WHERE n.user_id = u.id) ORDER BY u.id LIMIT 2";
    let off = Choices {
        in_order: Some(InOrder {
            sorted_blocks: false,
            ..InOrder::ALL
        }),
        ..always()
    };
    let (got, fired) = planned(&tx, text, &off);
    assert_eq!(made(&fired), [0, 0, 0], "{text}\n{got}");
}

/// The copy (section 3): the subquery as its own pass left it, a sort key it does not read
/// gone, a `DISTINCT` proved away. A plain subquery in its `FROM` is not merged into a
/// block that runs for each row (`docs/sql-from-merge-plan.md`, section 5), and stays: a
/// copy holds tables alone until a level already read is let through (section 12).
#[test]
fn the_copy_is_what_its_read_half_left() {
    let (_c, _magoi, db) = setup_tables("sql_sub_joins_copy");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    for text in [
        "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM notes n WHERE n.user_id = u.id \
         ORDER BY n.body)",
        "SELECT u.id FROM users u WHERE u.id IN (SELECT DISTINCT n.user_id FROM notes n \
         WHERE n.user_id = u.id)",
    ] {
        let (rows, fired) = same_rows(&mut tx, text, false);
        assert_eq!(fired, [1, 0, 0], "{text}");
        assert_eq!(sorted(rows), vec![vec![int(1)], vec![int(3)]], "{text}");
    }
    // A plain subquery in its `FROM`, not merged into a block that runs for each row, read
    // when the copy is taken: the set holds it read (section 12).
    let text = "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM (SELECT * FROM notes) m \
                WHERE m.user_id = u.id)";
    let (rows, fired) = same_rows(&mut tx, text, false);
    assert_eq!(fired, [1, 0, 0], "{text}");
    assert_eq!(sorted(rows), vec![vec![int(1)], vec![int(3)]], "{text}");
}

/// Every level of a nest (section 12): a nest of two and of three, each level a set; an
/// inner set whose outer value is two levels up, left as it is where taking its equality
/// away leaves a product (rule 12); a level that holds a subquery left as it is, which keeps
/// the levels around it as they are; and a subquery in `FROM` written in the subquery.
#[test]
fn every_level_of_a_nest() {
    let (_c, _magoi, db) = setup_tables("sql_sub_joins_nest");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    for (text, sets) in [
        (
            "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM orders o \
             WHERE o.user_id = u.id AND EXISTS (SELECT 1 FROM notes n WHERE n.user_id = o.user_id))",
            2,
        ),
        (
            "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM orders o \
             WHERE o.user_id = u.id AND EXISTS (SELECT 1 FROM notes n \
             WHERE n.user_id = o.user_id AND NOT EXISTS (SELECT 1 FROM orders p \
             WHERE p.id = n.id)))",
            3,
        ),
        // The innermost's outer value two levels up: its block `notes` and the set, whose
        // equality is the middle's correlating one, a product without it.
        (
            "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM orders o \
             WHERE o.user_id = u.id AND EXISTS (SELECT 1 FROM notes n WHERE n.user_id = u.id))",
            1,
        ),
        // A level that holds a subquery left as it is (a window) stays, and so does the one
        // around it.
        (
            "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM orders o \
             WHERE o.user_id = u.id AND EXISTS (SELECT 1 FROM notes n \
             WHERE n.user_id = o.user_id LIMIT 1))",
            0,
        ),
    ] {
        let (rows, fired) = same_rows(&mut tx, text, false);
        assert_eq!(fired.iter().sum::<u64>(), sets, "{text}\n{rows:?}");
    }
}

/// The set of section 5: a key of each type; TEXT in `nocase`, `a` and `A` one row of the
/// set; an INTEGER key against a REAL outer value and the reverse; `-0.0` and `0.0`; a
/// NULL key and a NULL outer value; two keys; a subquery that joins and one with a `LEFT`
/// join inside; and the order of a block's rows: the set never first where it groups, is a
/// `SELECT DISTINCT` or an arm, by the row a group shows and a REAL `sum`, and first where
/// nothing reaches a value and the lengths make it the cheaper.
#[test]
fn the_set_of_exists_and_in() {
    let (_c, _magoi, db) = setup_tables("sql_sub_joins_set");
    let mut tx = db.begin().unwrap();
    setup_tags(&mut tx);
    let cases: &[(&str, Vec<Vec<Value>>)] = &[
        (
            "SELECT t.id FROM tags t WHERE EXISTS (SELECT 1 FROM tags s WHERE s.name = t.name \
             AND s.id <> 1)",
            vec![vec![int(1)], vec![int(2)], vec![int(3)], vec![int(5)]],
        ),
        (
            "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM tags s WHERE s.score = u.id)",
            vec![vec![int(2)]],
        ),
        (
            "SELECT t.id FROM tags t WHERE EXISTS (SELECT 1 FROM users s WHERE s.id = t.score)",
            vec![vec![int(3)]],
        ),
        (
            // `a` and `A` one row of the set, in `nocase`.
            "SELECT t.id FROM tags t WHERE EXISTS (SELECT 1 FROM tags s WHERE s.name = t.name)",
            vec![vec![int(1)], vec![int(2)], vec![int(3)], vec![int(5)]],
        ),
        (
            // `-0.0` and `0.0` two values, as REALs are compared.
            "SELECT t.id FROM tags t WHERE t.id <> 1 AND EXISTS (SELECT 1 FROM tags s \
             WHERE s.score = t.score AND s.id = 1)",
            vec![],
        ),
        (
            "SELECT t.id FROM tags t WHERE NOT EXISTS (SELECT 1 FROM tags s \
             WHERE s.k = t.k AND s.id <> 4)",
            vec![vec![int(4)]],
        ),
        (
            "SELECT t.id FROM tags t WHERE EXISTS (SELECT 1 FROM tags s WHERE s.k = t.k \
             AND s.name = t.name AND s.id <> 2)",
            vec![vec![int(1)], vec![int(2)], vec![int(3)], vec![int(5)]],
        ),
        (
            "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM orders o JOIN notes n \
             ON n.user_id = o.user_id WHERE o.user_id = u.id)",
            vec![vec![int(1)], vec![int(3)]],
        ),
        (
            "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM orders o LEFT JOIN notes n \
             ON n.id = o.id WHERE o.user_id = u.id AND n.id IS NULL)",
            vec![],
        ),
        (
            "SELECT u.id FROM users u WHERE u.age IN (SELECT o.at + 0 FROM orders o \
             WHERE o.user_id = u.id)",
            vec![],
        ),
    ];
    for (text, want) in cases {
        let (rows, fired) = same_rows(&mut tx, text, false);
        assert_eq!(sorted(rows), *want, "{text}");
        assert!(fired != [0, 0, 0] || text.contains("o.at + 0"), "{text}");
    }
    // The order of the block's rows reaches a value: the set held after the block's table,
    // the sequence the reference's.
    for text in [
        "SELECT t.k, t.name, sum(t.score) FROM tags t WHERE EXISTS (SELECT 1 FROM tags s \
         WHERE s.k = t.k) GROUP BY t.k",
        "SELECT DISTINCT t.name FROM tags t WHERE EXISTS (SELECT 1 FROM tags s \
         WHERE s.k = t.k)",
        "SELECT t.name FROM tags t WHERE EXISTS (SELECT 1 FROM tags s WHERE s.k = t.k) \
         UNION SELECT s.name FROM tags s",
        "SELECT x.n FROM (SELECT t.name AS n FROM tags t WHERE EXISTS (SELECT 1 FROM tags s \
         WHERE s.k = t.k)) x GROUP BY x.n",
        // A `LIMIT` with no sort key: the rows of lowest id (a departure from section 16).
        "SELECT t.id FROM tags t WHERE EXISTS (SELECT 1 FROM tags s WHERE s.k = t.k) LIMIT 2",
    ] {
        let given = Choices {
            lengths: Some(vec![1_000_000]),
            ..always()
        };
        let (plan, fired) = planned(&tx, text, &given);
        assert_eq!(made(&fired), [1, 0, 0], "{text}\n{plan}");
        let (table, set) = (plan.find("tags AS t"), plan.find("(subquery 0) AS s0"));
        assert!(table.is_some() && table < set, "{text}\n{plan}");
        same_rows(&mut tx, text, true);
        let reference = Choices {
            order: LoopOrder::Written,
            reads: Reads::Held,
            ..Choices::default()
        };
        let want = rows_with(&mut tx, text, &reference, 0, u64::MAX).unwrap();
        assert_eq!(
            rows_with(&mut tx, text, &given, 0, u64::MAX).unwrap(),
            want,
            "{text}"
        );
    }
    // Nothing reaches a value: the set first, `users` looked up by its key, where its
    // length makes that the cheaper.
    let text = "SELECT u.name FROM users u WHERE EXISTS (SELECT 1 FROM notes n \
                WHERE n.user_id = u.id)";
    let given = Choices {
        lengths: Some(vec![1_000_000]),
        ..always()
    };
    let (plan, _) = planned(&tx, text, &given);
    assert!(
        plan.starts_with("join\n  scan (subquery 0) AS s0"),
        "{plan}"
    );
    assert!(plan.contains("lookup users AS u"), "{plan}");
}

/// `NOT EXISTS` and `NOT IN` (section 6): rows with and without a match; a `NOT IN` with a
/// NULL on either side left as it is; and never NULL by a `WHERE` that refuses it.
#[test]
fn the_set_of_not_exists_and_not_in() {
    let (_c, _magoi, db) = setup_tables("sql_sub_joins_anti");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    for (text, want, fired) in [
        (
            "SELECT u.id FROM users u WHERE NOT EXISTS (SELECT 1 FROM orders o \
             WHERE o.user_id = u.id AND o.at > 15)",
            vec![vec![int(2)]],
            [0, 1, 0],
        ),
        (
            "SELECT u.id FROM users u WHERE u.age IS NOT NULL AND u.age NOT IN \
             (SELECT o.at FROM orders o WHERE o.user_id = u.id AND o.at IS NOT NULL)",
            vec![vec![int(1)], vec![int(3)]],
            [0, 1, 0],
        ),
        (
            // A NULL among the values: no row.
            "SELECT u.id FROM users u WHERE u.id NOT IN (SELECT n.user_id FROM notes n \
             WHERE n.id >= u.id)",
            vec![],
            [0, 0, 0],
        ),
        (
            "SELECT u.id FROM users u WHERE u.age NOT IN (SELECT o.at FROM orders o \
             WHERE o.user_id = u.id AND o.at IS NOT NULL)",
            vec![vec![int(1)], vec![int(2)], vec![int(3)]],
            [0, 0, 0],
        ),
    ] {
        let (rows, got) = same_rows(&mut tx, text, false);
        assert_eq!(sorted(rows), want, "{text}");
        assert_eq!(got, fired, "{text}");
    }
}

/// An aggregate below the join (section 7): each aggregate over no row, one row and
/// several; `count(DISTINCT x)`; an item of two aggregates and a constant; two subqueries
/// in one list; an item that fails for a row as the subquery's did; the block a grouping,
/// a `SELECT DISTINCT` and an arm.
#[test]
fn the_aggregate_below_the_join() {
    let (_c, _magoi, db) = setup_tables("sql_sub_joins_grouped");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let n = Value::Null;
    let real = Value::Real;
    for (text, want) in [
        (
            "SELECT u.id, (SELECT count(o.at) FROM orders o WHERE o.user_id = u.id) FROM users u",
            vec![
                vec![int(1), int(2)],
                vec![int(2), int(0)],
                vec![int(3), int(1)],
            ],
        ),
        (
            "SELECT u.id, (SELECT min(o.at) FROM orders o WHERE o.user_id = u.id) FROM users u",
            vec![
                vec![int(1), int(10)],
                vec![int(2), n.clone()],
                vec![int(3), int(30)],
            ],
        ),
        (
            "SELECT u.id, (SELECT avg(o.at) FROM orders o WHERE o.user_id = u.id) FROM users u",
            vec![
                vec![int(1), real(15.0)],
                vec![int(2), n.clone()],
                vec![int(3), real(30.0)],
            ],
        ),
        (
            "SELECT u.id, (SELECT sum(o.total) FROM orders o WHERE o.user_id = u.id) FROM users u",
            vec![
                vec![int(1), real(12.5)],
                vec![int(2), n.clone()],
                vec![int(3), real(1.0)],
            ],
        ),
        (
            "SELECT u.id, (SELECT count(DISTINCT o.user_id) FROM orders o \
             WHERE o.user_id = u.id) FROM users u",
            vec![
                vec![int(1), int(1)],
                vec![int(2), int(0)],
                vec![int(3), int(1)],
            ],
        ),
        (
            "SELECT u.id, (SELECT max(o.at) - min(o.at) + 1 FROM orders o \
             WHERE o.user_id = u.id) FROM users u",
            vec![
                vec![int(1), int(11)],
                vec![int(2), n.clone()],
                vec![int(3), int(1)],
            ],
        ),
        (
            "SELECT u.id, (SELECT count(*) FROM orders o WHERE o.user_id = u.id), \
             (SELECT max(n.id) FROM notes n WHERE n.user_id = u.id) FROM users u",
            vec![
                vec![int(1), int(2), int(1)],
                vec![int(2), int(0), n.clone()],
                vec![int(3), int(1), int(2)],
            ],
        ),
    ] {
        let (rows, fired) = same_rows(&mut tx, text, false);
        assert_eq!(sorted(rows), want, "{text}");
        assert!(fired[2] > 0, "{text}");
    }
    // An item that fails for a row, as the subquery did.
    let text = "SELECT u.id, (SELECT count(*) * 9223372036854775807 FROM orders o \
                WHERE o.user_id = u.id) FROM users u";
    let reference = Choices {
        reads: Reads::Held,
        ..Choices::default()
    };
    let want = format!(
        "{:?}",
        rows_with(&mut tx, text, &reference, 0, u64::MAX).unwrap_err()
    );
    assert_eq!(made(&planned(&tx, text, &always()).1), [0, 0, 1]);
    let got = format!(
        "{:?}",
        rows_with(&mut tx, text, &always(), 0, u64::MAX).unwrap_err()
    );
    assert_eq!(got, want, "{text}");
    // The block a grouping, a `SELECT DISTINCT` and an arm: the sequence the reference's.
    for text in [
        "SELECT u.age, count(*), (SELECT count(*) FROM orders o WHERE o.user_id = u.age) \
         FROM users u GROUP BY u.age",
        "SELECT DISTINCT (SELECT count(*) FROM orders o WHERE o.user_id = u.id) FROM users u",
        "SELECT (SELECT count(*) FROM orders o WHERE o.user_id = u.id) FROM users u \
         UNION ALL SELECT n.id FROM notes n",
    ] {
        let (_, fired) = same_rows(&mut tx, text, true);
        assert_eq!(fired, [0, 0, 1], "{text}");
    }
}

/// A scalar in a grouping with no key (the review's): correlated by values captured
/// further out alone, it is turned away, since over no row the grouping shows a row of
/// NULLs where the subquery still finds its rows, and over rows too; with an equality on a
/// column of the block's row, under a `GROUP BY` or in a plain block it is made a join.
/// Each against the reference under `Always` and under the default, over no row and over
/// rows.
#[test]
fn a_grouping_of_no_key_over_no_row() {
    let (_c, _magoi, db) = setup_tables("sql_sub_joins_no_key");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    run(
        &mut tx,
        "CREATE TABLE empty_t (id INTEGER PRIMARY KEY, v INTEGER)",
    )
    .unwrap();
    let reference = Choices {
        order: LoopOrder::Written,
        reads: Reads::Held,
        ..Choices::default()
    };
    let by_default = |tx: &mut Tx<Sim>, text: &str| {
        let want = rows_with(tx, text, &reference, 0, u64::MAX).unwrap();
        let got = rows_with(tx, text, &Choices::default(), WALK_FACTOR, u64::MAX).unwrap();
        assert_eq!(sorted(got), sorted(want.clone()), "{text}: the default");
        sorted(want)
    };
    let n = Value::Null;
    // Turned away: over no row the reference counts `ann`'s and `cy`'s notes.
    for (text, want) in [
        (
            "SELECT a.id, (SELECT count(*) + (SELECT count(*) FROM notes n \
             WHERE n.user_id = a.id) FROM empty_t) FROM users a",
            vec![
                vec![int(1), int(1)],
                vec![int(2), int(0)],
                vec![int(3), int(1)],
            ],
        ),
        (
            "SELECT a.id, (SELECT count(*) + length((SELECT max(n.body) FROM notes n \
             WHERE n.user_id = a.id)) FROM empty_t) FROM users a",
            vec![
                vec![int(1), int(1)],
                vec![int(2), n.clone()],
                vec![int(3), int(1)],
            ],
        ),
        (
            "SELECT a.id, (SELECT count(*) + (SELECT count(*) FROM notes n \
             WHERE n.user_id = a.id) FROM orders e) FROM users a",
            vec![
                vec![int(1), int(4)],
                vec![int(2), int(3)],
                vec![int(3), int(4)],
            ],
        ),
    ] {
        stays(&mut tx, text);
        assert_eq!(by_default(&mut tx, text), want, "{text}");
    }
    // Made a join: an equality on the block's column beside the captured one, a `GROUP
    // BY`, a plain block.
    for text in [
        "SELECT a.id, (SELECT count(*) + (SELECT count(*) FROM notes n \
         WHERE n.user_id = a.id AND n.id = e.id) FROM empty_t e) FROM users a",
        "SELECT a.id, (SELECT count(*) + (SELECT count(*) FROM notes n \
         WHERE n.user_id = a.id AND n.id = e.id) FROM orders e) FROM users a",
        "SELECT a.id, (SELECT max(e.at) + (SELECT max(n.id) FROM notes n \
         WHERE n.user_id = a.id AND n.id = e.id) FROM orders e) FROM users a",
        "SELECT a.id, (SELECT count(*) + (SELECT count(*) FROM notes n \
         WHERE n.user_id = a.id) FROM empty_t e GROUP BY e.v) FROM users a",
        "SELECT a.id, (SELECT count(*) + (SELECT count(*) FROM notes n \
         WHERE n.user_id = a.id) FROM orders e WHERE e.id = 1 GROUP BY e.user_id) \
         FROM users a",
        "SELECT a.id, (SELECT (SELECT count(*) FROM notes n WHERE n.user_id = a.id) \
         FROM empty_t e) FROM users a",
        "SELECT a.id, (SELECT (SELECT count(*) FROM notes n WHERE n.user_id = a.id) \
         FROM orders e WHERE e.id = 1) FROM users a",
    ] {
        let (_, fired) = same_rows(&mut tx, text, false);
        assert!(fired[2] > 0, "{text}");
        by_default(&mut tx, text);
    }
}

/// Applied and undone (section 8): a set past what a held table may hold undone, the
/// block, with its aggregates' positions moved, equal to what it was; and a condition of
/// the block carried into the set.
#[test]
fn applied_undone_and_carried_into() {
    use crate::sql::plan::sub::{CHECK_UNDO, HELD_BYTES};
    let (_c, _magoi, db) = setup_tables("sql_sub_joins_undone");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    for text in [
        "SELECT u.age, count(*), max(u.id) FROM users u WHERE EXISTS (SELECT 1 FROM notes n \
         WHERE n.user_id = u.id) AND u.id > 0 GROUP BY u.age HAVING count(*) > 0 \
         ORDER BY count(*)",
        "SELECT u.age, count(*), (SELECT max(n.id) FROM notes n WHERE n.user_id = u.age) \
         FROM users u GROUP BY u.age ORDER BY max(u.id)",
        "SELECT u.id FROM users u WHERE 10 / u.id > 0 AND NOT EXISTS (SELECT 1 FROM notes n \
         WHERE n.user_id = u.id) AND 10 / u.id > 1",
    ] {
        CHECK_UNDO.set(true);
        HELD_BYTES.set(Some(1));
        let (plan, fired) = planned(&tx, text, &always());
        HELD_BYTES.set(None);
        CHECK_UNDO.set(false);
        assert_eq!(made(&fired), [0, 0, 0], "{text}\n{plan}");
        assert_eq!(
            fired[Rule::Carried as usize],
            0,
            "{text}: carried into a set undone"
        );
        assert_eq!(plan, planned(&tx, text, &merges()).0, "{text}");
        assert_eq!(
            made(&planned(&tx, text, &always()).1).iter().sum::<u64>(),
            1
        );
        same_rows(&mut tx, text, true);
    }
    // Carried into: `u.id = 3` gives the set `user_id = 3`.
    let text = "SELECT u.name FROM users u WHERE u.id = 3 AND EXISTS (SELECT 1 FROM notes n \
                WHERE n.user_id = u.id)";
    let (plan, fired) = planned(&tx, text, &always());
    assert_eq!(fired[Rule::Carried as usize], 1, "{plan}");
    assert!(plan.contains("filter: user_id = 3"), "{plan}");
    assert_eq!(
        same_rows(&mut tx, text, false).0,
        vec![vec![Value::text("cy")]]
    );
}

/// Conditions that can fail (section 11): one of the block after the subquery, at its
/// table, and at a later table written before it, evaluated only on the rows it keeps, as
/// the reference evaluates it; one inside a group, which keeps the subquery as it is; and
/// a subquery after it run only for the rows it kept.
#[test]
fn conditions_that_can_fail_wait() {
    let (_c, _magoi, db) = setup_tables("sql_sub_joins_fail");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    run(&mut tx, "INSERT INTO users VALUES (4, 'dee', 0)").unwrap();
    for text in [
        // `u.age` is 0 for `dee`, whom no note names.
        "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM notes n WHERE n.user_id = u.id) \
         AND 10 / u.age > 0",
        "SELECT u.id FROM users u JOIN orders o ON o.user_id = u.id AND 100 / o.at > 0 \
         WHERE EXISTS (SELECT 1 FROM notes n WHERE n.user_id = u.id) AND 10 / u.age > 0",
        "SELECT u.id FROM users u, users v WHERE v.id = u.id AND 10 / (v.age + 0 * u.id) > 0 \
         AND EXISTS (SELECT 1 FROM notes n WHERE n.user_id = u.id)",
        "SELECT u.id FROM users u WHERE u.id IN (SELECT n.user_id FROM notes n \
         WHERE n.id = u.id OR n.id <> u.id AND n.user_id = u.id) AND 10 / u.age > 0",
    ] {
        same_rows(&mut tx, text, false);
    }
    let text = "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM notes n \
                WHERE n.user_id = u.id) AND 10 / u.age > 0";
    let (plan, _) = planned(&tx, text, &always());
    assert!(
        plan.contains("joining: s0.user_id = u.id AND 10 / u.age > 0"),
        "{plan}"
    );
    // Inside a group, after the subquery's table: stays.
    stays(
        &mut tx,
        "SELECT u.id FROM users u LEFT JOIN orders o ON o.user_id = u.id AND 100 / o.at > 0 \
         WHERE EXISTS (SELECT 1 FROM notes n WHERE n.user_id = u.id)",
    );
    // A subquery after it, run for the rows it kept: `ann` and `cy`.
    let text = "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM notes n \
                WHERE n.user_id = u.id) AND (SELECT count(*) FROM orders o \
                WHERE o.user_id = u.id AND o.at / 1 > 0) > 0";
    let plan = plan_with(&tx, text, &always());
    note::runs();
    let got = crate::sql::exec::run_held(&mut tx, plan, 0, u64::MAX).unwrap();
    assert_eq!(
        sorted(got.rows().to_vec()),
        vec![vec![int(1)], vec![int(3)]]
    );
    assert_eq!(
        note::runs(),
        3,
        "the set once, the scalar for each of its two rows"
    );
}

/// Weighed by the estimate (section 10): each candidate applied, costed and kept where the
/// block costs less with it, by its tables' own lengths; the four rows of section 10's
/// table, 1,000 users and 10,000 orders, ten a user, with no index on the correlating
/// column and with one, at the prices `docs/chunked-rows-plan.md` set since, under which the
/// indexed count is run for each user and no longer made a join; what the plan reads; and a block that runs for each row, whose
/// set's whole cost is counted in the one run weighed. With none of `docs/sql-new-reads-plan.md`'s
/// reads (a set keyed, a lookup kept): the table's reads as the plan had them, which that
/// plan's gate 1 measured again with them (its section 15).
#[test]
fn weighed_by_the_estimate() {
    use crate::sql::plan::sub::WEIGHED;
    let (_c, _magoi, db) = setup_tables("sql_sub_joins_weighed");
    let mut tx = db.begin().unwrap();
    for statement in [
        "CREATE TABLE users (id INTEGER PRIMARY KEY, g INTEGER)",
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER, v INTEGER)",
        "CREATE TABLE indexed (id INTEGER PRIMARY KEY, user_id INTEGER, v INTEGER)",
        "CREATE INDEX indexed_user ON indexed (user_id)",
    ] {
        run(&mut tx, statement).unwrap();
    }
    let users: Vec<String> = (1..=1_000).map(|i| format!("({i}, {})", i % 7)).collect();
    run(
        &mut tx,
        &format!("INSERT INTO users VALUES {}", users.join(", ")),
    )
    .unwrap();
    for table in ["orders", "indexed"] {
        for chunk in 0..10 {
            let rows: Vec<String> = (0..1_000)
                .map(|k| {
                    let id = chunk * 1_000 + k + 1;
                    format!("({id}, {}, {})", (id - 1) / 10 + 1, id % 3)
                })
                .collect();
            run(
                &mut tx,
                &format!("INSERT INTO {table} VALUES {}", rows.join(", ")),
            )
            .unwrap();
        }
    }
    let chosen = Choices {
        weigh: Some(Weigh::Chosen),
        new_reads: Some(NewReads::NONE),
        ..Choices::default()
    };
    let cases = [
        (
            "SELECT u.id, (SELECT count(*) FROM orders o WHERE o.user_id = u.id) FROM users u",
            true,
        ),
        (
            "SELECT u.id, (SELECT count(*) FROM indexed o WHERE o.user_id = u.id) FROM users u",
            false,
        ),
        (
            "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM orders o WHERE o.user_id = u.id)",
            true,
        ),
        (
            "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM indexed o \
             WHERE o.user_id = u.id)",
            false,
        ),
    ];
    for (text, kept) in cases {
        WEIGHED.take();
        note::lengths();
        let (plan, fired) = planned(&tx, text, &chosen);
        let lengths = note::lengths();
        let weighed = WEIGHED.take();
        eprintln!("{text}: as it is and with the set {weighed:?}");
        assert_eq!(weighed.len(), 1, "{text}");
        let (before, after) = weighed[0];
        // Section 10's rows at today's prices, not the table's own numbers, the block's own read
        // of 1,000 rows beside each.
        let want = match (text.contains("indexed"), text.contains("EXISTS")) {
            (false, false) => (10_001_000.0, 312_000.0),
            (true, false) => (125_000.0, 312_000.0),
            (false, true) => (1_001_000.0, 32_000.0),
            (true, true) => (13_400.0, 32_000.0),
        };
        let near = |a: f64, b: f64| (a - b).abs() <= b * 0.01;
        assert!(
            near(before, want.0) && near(after, want.1),
            "{text}: {before} and {after}, not {want:?}"
        );
        assert_eq!(
            after < before,
            kept,
            "{text}: {before} against {after}\n{plan}"
        );
        assert_eq!(made(&fired).iter().sum::<u64>() > 0, kept, "{text}\n{plan}");
        // The block's table and the set's are read for their lengths.
        assert!(lengths >= 2, "{text}: {lengths}");
        // Under `Never`, nothing more is read than before.
        let never = Choices {
            weigh: Some(Weigh::Never),
            ..Choices::default()
        };
        note::lengths();
        planned(&tx, text, &never);
        let default = note::lengths();
        planned(&tx, text, &merges());
        assert_eq!(default, note::lengths(), "{text}");
    }
    // A block that runs for each row: the set inside it is weighed in one run, its whole
    // cost counted there.
    WEIGHED.take();
    let text = "SELECT u.id FROM users u WHERE u.id < 3 AND EXISTS (SELECT 1 FROM orders o \
                WHERE o.v = u.g AND EXISTS (SELECT 1 FROM orders p WHERE p.user_id = o.id))";
    let (plan, _) = planned(&tx, text, &chosen);
    let weighed = WEIGHED.take();
    assert!(!weighed.is_empty(), "{plan}");
    for (before, after) in weighed {
        assert!(
            after > 10_000.0,
            "the set's own read in the one run: {after}, {before}"
        );
    }
    let want = sorted(query(&mut tx, text));
    let got = sorted(rows_with(&mut tx, text, &chosen, WALK_FACTOR, u64::MAX).unwrap());
    assert_eq!(got, want, "{text}");
}

/// A tie is not kept by the weighing (section 10): the set must cost less.
#[test]
fn a_tie_is_undone() {
    use crate::sql::plan::sub::keeps;
    assert!(keeps(100.0, 99.0));
    assert!(!keeps(100.0, 100.0));
    assert!(!keeps(100.0, 101.0));
}

/// The rule (section 9, as step 5's gate decided it, 29 November 2026): a candidate made a
/// join where no index answers its correlation, the query can keep more than one row, and,
/// for `EXISTS` and `NOT EXISTS`, the correlation's outer columns are a key of its rows and an
/// `EXISTS` is under no `LIMIT` without a sort key; each form with an index on its key and
/// with none; a subquery that joins, one table's read made from the captured value; and a
/// made read from a set alone, which answers no correlation.
#[test]
fn the_rule() {
    use crate::sql::plan::sub::answers_correlation;
    let (_c, _magoi, db) = setup_tables("sql_sub_joins_rule");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    for (text, want) in [
        // No index on `notes.user_id`: made a join; `orders.user_id` has one: left.
        (
            "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM notes n WHERE n.user_id = u.id)",
            [1, 0, 0],
        ),
        (
            "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM orders o WHERE o.user_id = u.id)",
            [0, 0, 0],
        ),
        (
            "SELECT u.id FROM users u WHERE NOT EXISTS (SELECT 1 FROM notes n \
             WHERE n.user_id = u.id)",
            [0, 1, 0],
        ),
        (
            "SELECT u.id FROM users u WHERE u.id IN (SELECT n.user_id FROM notes n \
             WHERE n.body = u.name)",
            [1, 0, 0],
        ),
        (
            "SELECT u.id FROM users u WHERE u.id NOT IN (SELECT n.id FROM notes n \
             WHERE n.body = u.name)",
            [0, 1, 0],
        ),
        (
            "SELECT u.id, (SELECT count(*) FROM notes n WHERE n.user_id = u.id) FROM users u",
            [0, 0, 1],
        ),
        (
            "SELECT u.id, (SELECT count(*) FROM orders o WHERE o.user_id = u.id) FROM users u",
            [0, 0, 0],
        ),
        // One row at most, a key held to a constant: left.
        (
            "SELECT u.id FROM users u WHERE u.id = 2 AND EXISTS (SELECT 1 FROM notes n \
             WHERE n.user_id = u.id)",
            [0, 0, 0],
        ),
        (
            "SELECT u.id, (SELECT count(*) FROM notes n WHERE n.user_id = u.id) FROM users u \
             WHERE u.id = 2",
            [0, 0, 0],
        ),
        // `EXISTS` of outer values that are no key (each value's answer kept): left; an
        // aggregate of them made one.
        (
            "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM notes n WHERE n.user_id = u.age)",
            [0, 0, 0],
        ),
        (
            "SELECT u.id, (SELECT count(*) FROM notes n WHERE n.user_id = u.age) FROM users u",
            [0, 0, 1],
        ),
        // An `EXISTS` under a `LIMIT` with no sort key: left; a `NOT EXISTS` made one.
        (
            "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM notes n WHERE n.user_id = u.id) \
             LIMIT 1",
            [0, 0, 0],
        ),
        (
            "SELECT u.id FROM users u WHERE NOT EXISTS (SELECT 1 FROM notes n \
             WHERE n.user_id = u.id) LIMIT 1",
            [0, 1, 0],
        ),
        // A conjunct of an inner join's `ON`, of the block's scope.
        (
            "SELECT u.id FROM users u JOIN orders o ON o.user_id = u.id \
             AND o.at IN (SELECT n.id FROM notes n WHERE n.body = u.name)",
            [1, 0, 0],
        ),
        // A subquery that joins, one table's read made from the captured value: left.
        (
            "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM notes n JOIN orders o \
             ON o.id = n.id WHERE o.user_id = u.id)",
            [0, 0, 0],
        ),
    ] {
        let (plan, fired) = planned(&tx, text, &Choices::default());
        assert_eq!(made(&fired), want, "{text}\n{plan}");
        same_rows(&mut tx, text, false);
    }
    // A made read from a set alone answers no correlation; one from a captured value does.
    let read_of = |text: &str| {
        let merges = merges();
        match plan_with(&tx, text, &merges).0 {
            crate::sql::plan::Node::Query { filter, .. } => {
                let filter = filter.expect("a filter");
                super::support::subquery_of(&filter).node.clone()
            }
            other => panic!("{other:?}"),
        }
    };
    let by_set = read_of(
        "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM orders o \
         WHERE o.user_id IN (SELECT n.user_id FROM notes n) AND o.at = u.age)",
    );
    assert!(format!("{by_set:?}").contains("Made"), "{by_set:?}");
    assert!(!answers_correlation(&by_set), "{by_set:?}");
    let by_captured = read_of(
        "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM orders o WHERE o.user_id = u.id)",
    );
    assert!(answers_correlation(&by_captured), "{by_captured:?}");
}
