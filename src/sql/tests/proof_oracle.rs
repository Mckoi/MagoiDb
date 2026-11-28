//! The oracle of the proofs (`docs/sql-proofs-plan.md`, section 19, `proof_oracle`;
//! `PROOF_ORACLE_SEED`, `PROOF_ORACLE_N`): tables of its own, whose keys the six other
//! oracles' tables lack, so that the rules fire on them. `k1` has an INTEGER primary key, a
//! NOT NULL TEXT column in `nocase` with a unique index (`name`), a unique index on a
//! nullable column (`u`), a unique index of two NOT NULL columns (`a`, `b`) and columns
//! with no index; `k2`'s key is `k1`'s (`k1_id`); `k3` has no key; `k4`'s TEXT key, in
//! `binary`, holds values equal in `nocase`. Each statement is drawn of a rule's shape or
//! of one beside it that must not fire (the nullable unique column, the other collation,
//! the table read by one more expression, the `ON` that holds half a key, the conjunct that
//! does not refuse a NULL, the arms that meet in one value, the subquery correlated or of
//! another `By`, the block whose order reaches a value: the review), and run three ways: the reference (every table
//! scanned and held, the loops as written); `Rewrites::Conditions`; and `Rewrites::On`, at
//! a factor of 0, of `WALK_FACTOR` and of `u64::MAX`, with the loops as written and as the
//! planner chooses them.
//!
//! - **The rows of the three are one set**, each row as often. No statement drawn has
//!   values that rest on the order of a join's loops: a join's grouping shows no column
//!   that is not a key, and no column is REAL.
//! - **The sequence**: where no rule of section 17's last three rows fired (a `DISTINCT`
//!   proved away, a sorted subquery in `FROM`, an outer join made inner, a table moved),
//!   nor a `LEFT` join dropped, `On` gives `Conditions`' sequence at each factor, the loops
//!   as written. Where one fired: with no window the set is enough; with a window, each
//!   row given is one of the rows of the statement without its window, the count is the
//!   window's, and the rows are in the order of the statement's sort keys, which are its
//!   result columns.
//! - **Errors**: with the loops as written, `Conditions` and `On` fail only where the
//!   reference fails; with the loops chosen, the rows are held wherever both run. A
//!   `RIGHT` join made inner is read in a new order even as written (its table after
//!   those before it, where the reference reads it first), which section 17 lets fail
//!   elsewhere; none drawn here has a conjunct that fails by it (`join_oracle`'s fifth
//!   check holds such joins in the reference's order).
//! - **What fired**: each rule built is counted on the statements it fired on, above zero;
//!   each shape that must not fire a rule fired none of it.
//! - **What is known**: `check_known` on every statement's reference rows, and each line of
//!   section 5 asserted of a statement of its shape.

use std::cmp::Ordering;

use super::support::{Facts, Sim, check_known, check_text, run, setup_tables};
use crate::model::tables::{Tx, Value};
use crate::sql::exec::note::{self, RULES, Rule};
use crate::sql::exec::{self, WALK_FACTOR};
use crate::sql::plan::{Choices, LoopOrder, Reads, Rewrites};
use crate::sql::{self, Error, Params};
use crate::test_support::{Rng, reference_cmp};

/// The rules built so far, each asserted to fire on a statement.
const BUILT: &[Rule] = &[
    Rule::Merged,
    Rule::Distinct,
    Rule::Keys,
    Rule::Holder,
    Rule::Shared,
    Rule::UnionAll,
    Rule::Dropped,
    Rule::Inner,
    Rule::Lent,
    Rule::Crossed,
];

/// The rules after which `On`'s sequence may differ from `Conditions`': this plan's, and
/// a subquery in `FROM` merged or carried into (`docs/sql-from-merge-plan.md`, section 13).
const REORDER: &[Rule] = &[
    Rule::Distinct,
    Rule::Inner,
    Rule::Crossed,
    Rule::Dropped,
    Rule::FromMerged,
    Rule::Carried,
];

/// The oracle's tables, which `from_oracle` takes too.
pub(super) fn tables(tx: &mut Tx<Sim>) {
    for text in [
        "CREATE TABLE k1 (id INTEGER PRIMARY KEY, name TEXT NOT NULL COLLATE nocase, \
         u INTEGER, a INTEGER NOT NULL, b INTEGER NOT NULL, x INTEGER, t TEXT, \
         UNIQUE (name), UNIQUE (u), UNIQUE (a, b))",
        "CREATE INDEX k1_x ON k1 (x)",
        "CREATE TABLE k2 (k1_id INTEGER PRIMARY KEY, y INTEGER, s TEXT)",
        "CREATE TABLE k3 (k1_id INTEGER, z INTEGER, w TEXT)",
        "CREATE INDEX k3_k1_id ON k3 (k1_id)",
        "CREATE TABLE k4 (id INTEGER PRIMARY KEY, s TEXT NOT NULL, UNIQUE (s))",
        "INSERT INTO k4 VALUES (1, 'b'), (2, 'B'), (3, 'a'), (4, 'A'), (5, 'c')",
        "INSERT INTO k1 VALUES (1, 'a', 1, 1, 1, 0, 'a'), (2, 'B', NULL, 1, 2, 1, 'A'), \
         (3, 'c', 3, 2, 1, 2, 'b'), (4, 'D', NULL, 2, 2, NULL, 'B'), \
         (5, 'e', 5, 3, 1, 0, NULL), (6, 'F', 6, 3, 2, 3, 'c'), (7, 'g', NULL, 4, 1, 1, 'C'), \
         (8, 'H', 8, 4, 2, 2, 'a'), (9, 'i', 9, 5, 1, NULL, 'b'), (10, 'J', NULL, 5, 2, 4, 'x')",
        "INSERT INTO k2 VALUES (1, 10, 'p'), (2, NULL, 'P'), (4, 0, 'q'), (5, 3, NULL), \
         (7, 1, 'q'), (11, 2, 'r')",
        "INSERT INTO k3 VALUES (1, 1, 'a'), (1, 2, 'b'), (2, 0, 'a'), (3, NULL, 'c'), \
         (3, 3, 'C'), (5, 0, NULL), (NULL, 4, 'd'), (12, 1, 'e'), (6, 2, 'a'), (8, 1, 'A')",
    ] {
        run(tx, text).unwrap_or_else(|e| panic!("{text}: {e:?}"));
    }
}

/// A select item: its text, and whether its TEXT is compared under `nocase`.
#[derive(Clone)]
struct Item {
    text: String,
    nocase: bool,
}

fn item(text: &str) -> Item {
    Item {
        text: text.to_string(),
        nocase: false,
    }
}

fn nocase(text: &str) -> Item {
    Item {
        text: text.to_string(),
        nocase: true,
    }
}

/// A sort key: a result column, a collation written, and whether it is `DESC`.
#[derive(Clone, Copy)]
struct SortKey {
    column: usize,
    collate: Option<&'static str>,
    desc: bool,
}

fn key(column: usize) -> SortKey {
    SortKey {
        column,
        collate: None,
        desc: false,
    }
}

/// A statement drawn: one `SELECT`, or a compound of its arms; its tail; the rules it must
/// not fire; and the line of section 5 it is drawn to assert.
#[derive(Default, Clone)]
struct Q {
    distinct: bool,
    items: Vec<Item>,
    from: String,
    filter: Vec<String>,
    group: Vec<String>,
    having: Option<String>,
    /// The arms after the first, each with its operator.
    arms: Vec<(&'static str, Q)>,
    order: Vec<SortKey>,
    /// A sort key after `order`'s, of no result column, which the proofs drop: no order is
    /// held of it.
    extra: Option<&'static str>,
    /// `LIMIT count OFFSET offset`.
    window: Option<(u64, u64)>,
    /// The sources' lengths the loops are chosen by, in place of the lengths read: so that
    /// a table read across a `LEFT` join (section 15) is the cheaper order.
    lengths: Option<Vec<u64>>,
    not: Vec<Rule>,
    line: Option<&'static str>,
}

impl Q {
    fn of(items: Vec<Item>, from: &str) -> Q {
        Q {
            items,
            from: from.to_string(),
            ..Q::default()
        }
    }

    fn not(mut self, rule: Rule) -> Q {
        self.not.push(rule);
        self
    }

    fn filter(mut self, conjunct: &str) -> Q {
        self.filter.push(conjunct.to_string());
        self
    }

    /// The `SELECT` alone, its items named `c0`, `c1`, ... in the first arm.
    fn select(&self, named: bool) -> String {
        let mut text = String::from("SELECT ");
        if self.distinct {
            text.push_str("DISTINCT ");
        }
        for (i, it) in self.items.iter().enumerate() {
            if i > 0 {
                text.push_str(", ");
            }
            text.push_str(&it.text);
            if named {
                text.push_str(&format!(" AS c{i}"));
            }
        }
        text.push_str(" FROM ");
        text.push_str(&self.from);
        if !self.filter.is_empty() {
            text.push_str(" WHERE ");
            text.push_str(&self.filter.join(" AND "));
        }
        if !self.group.is_empty() {
            text.push_str(" GROUP BY ");
            text.push_str(&self.group.join(", "));
        }
        if let Some(having) = &self.having {
            text.push_str(" HAVING ");
            text.push_str(having);
        }
        text
    }

    /// The statement, with its window or without.
    fn text(&self, window: bool) -> String {
        let mut text = self.select(true);
        for (op, arm) in &self.arms {
            text.push_str(&format!(" {op} "));
            text.push_str(&arm.select(false));
        }
        if !self.order.is_empty() {
            let mut keys: Vec<String> = (self.order.iter())
                .map(|k| {
                    let mut key = format!("c{}", k.column);
                    if let Some(c) = k.collate {
                        key.push_str(&format!(" COLLATE {c}"));
                    }
                    if k.desc {
                        key.push_str(" DESC");
                    }
                    key
                })
                .collect();
            keys.extend(self.extra.map(String::from));
            text.push_str(" ORDER BY ");
            text.push_str(&keys.join(", "));
        }
        if window && let Some((count, offset)) = self.window {
            text.push_str(&format!(" LIMIT {count} OFFSET {offset}"));
        }
        text
    }

    /// Whether the sort key `k` compares under `nocase`.
    fn nocase(&self, k: &SortKey) -> bool {
        match k.collate {
            Some(c) => c == "nocase",
            None => self.items[k.column].nocase,
        }
    }

    /// How two result rows compare by the sort keys.
    fn compare(&self, a: &[Value], b: &[Value]) -> Ordering {
        for k in &self.order {
            let o = reference_cmp(self.nocase(k), &a[k.column], &b[k.column]);
            let o = if k.desc { o.reverse() } else { o };
            if o.is_ne() {
                return o;
            }
        }
        Ordering::Equal
    }
}

/// One of `items`.
fn pick<T: Clone>(r: &mut Rng, items: &[T]) -> T {
    items[r.below(items.len() as u64) as usize].clone()
}

/// A window one time in three: a count of 0 to 3, an offset of 0 to 2.
fn window(r: &mut Rng) -> Option<(u64, u64)> {
    r.one_in(3).then(|| (r.below(4), r.below(3)))
}

/// A random conjunct on `k1`, its columns qualified by `t`.
fn k1_conjunct(r: &mut Rng, t: &str) -> String {
    let n = r.below(5);
    pick(
        r,
        &[
            format!("{t}.x = {n}"),
            format!("{t}.x > {n}"),
            format!("{t}.u > {n}"),
            format!("{t}.a = {}", n + 1),
            format!("{t}.b = {}", 1 + n % 2),
            format!("{t}.t = 'a'"),
            format!("{t}.t = 'A'"),
            format!("{t}.name < 'e'"),
            format!("{t}.id IN (1, 3, {})", n + 5),
            format!("{t}.x IS NULL"),
            format!("{t}.x IS NOT NULL"),
            format!("{t}.a BETWEEN 2 AND {}", n + 2),
        ],
    )
}

/// Sort keys over some of `n` result columns, in a random order, one direction or both.
fn some_keys(r: &mut Rng, n: usize) -> Vec<SortKey> {
    let mut keys = Vec::new();
    for _ in 0..1 + r.below(n as u64) {
        keys.push(SortKey {
            column: r.below(n as u64) as usize,
            collate: None,
            desc: r.one_in(3),
        });
    }
    keys
}

/// Aggregates written twice (section 6): a grouping with a key, `count(*)` and `min(x)`
/// written twice; sorted by the key or not.
fn aggregates(r: &mut Rng) -> Q {
    let k = pick(r, &["k1.a", "k1.b", "k1.x", "k1.a + k1.b"]);
    let mut q = Q::of(
        vec![
            item(k),
            item("count(*)"),
            item("count(*)"),
            item("min(k1.x)"),
            item("min(k1.x)"),
            item("sum(k1.b)"),
        ],
        "k1",
    );
    q.group = vec![k.to_string()];
    if r.one_in(2) {
        q.having = Some(pick(r, &["count(*) > 1", "min(k1.x) >= 0", "count(*) > 0"]).into());
    }
    if q.not.is_empty() && r.one_in(3) {
        q.filter.push(k1_conjunct(r, "k1"));
    }
    q.order = match r.below(3) {
        0 => vec![key(0)],
        1 => vec![key(1), key(0)],
        _ => Vec::new(),
    };
    q.window = window(r);
    q
}

/// The row a group shows (section 6): `min(a)` written twice shows the group's first row,
/// one `max(a)` the row of the greatest.
fn shown(r: &mut Rng) -> Q {
    let extreme = pick(r, &["min(a), min(a)", "max(a), count(*)", "min(a), max(a)"]);
    let mut items: Vec<Item> = extreme.split(", ").map(item).collect();
    items.push(nocase("name"));
    items.push(item("x"));
    let mut q = Q::of(items, "k1");
    q.group = vec!["b".to_string()];
    if r.one_in(2) {
        q.order = vec![key(0)];
    }
    q
}

/// A `DISTINCT` proved away (section 7), and beside it the shapes that must not.
fn distinct(r: &mut Rng) -> Q {
    let mut q = match r.below(9) {
        0 => Q::of(vec![item("id"), item(pick(r, &["x", "t", "a"]))], "k1"),
        1 => Q::of(vec![nocase("name"), item("x")], "k1"),
        2 => Q::of(vec![item("name COLLATE binary"), item("x")], "k1").not(Rule::Distinct),
        3 => Q::of(vec![item("u"), item("x")], "k1").not(Rule::Distinct),
        4 => Q::of(vec![item("a"), item("b"), item("x")], "k1"),
        5 => Q::of(vec![item("a"), item("x")], "k1").not(Rule::Distinct),
        6 => Q::of(vec![item("x"), item("t")], "k1").filter(&format!("id = {}", 1 + r.below(10))),
        7 => {
            let mut q = Q::of(vec![item("x")], "k1").not(Rule::Distinct);
            q.window = Some((1, 0));
            q
        }
        _ => Q::of(vec![item("a"), item("x")], "k1")
            .filter("x = 2")
            .filter("b = 1"),
    };
    q.distinct = true;
    if q.not.is_empty() && r.one_in(3) {
        q.filter.push(k1_conjunct(r, "k1"));
    }
    if r.one_in(2) {
        q.order = some_keys(r, q.items.len());
    }
    if q.window.is_none() {
        q.window = window(r);
    }
    q
}

/// A `DISTINCT` over a join, and over a grouping.
fn distinct_more(r: &mut Rng) -> Q {
    let mut q = match r.below(5) {
        0 => Q::of(
            vec![item("k1.id"), item("k2.y")],
            "k1 LEFT JOIN k2 ON k2.k1_id = k1.id",
        ),
        1 => Q::of(
            vec![item("k1.id"), item("k3.z")],
            "k1 LEFT JOIN k3 ON k3.k1_id = k1.id",
        )
        .not(Rule::Distinct),
        2 => {
            let mut q = Q::of(vec![item("a"), item("count(*)")], "k1");
            q.group = vec!["a".into()];
            q
        }
        3 => {
            let mut q = Q::of(vec![item("count(*)")], "k1").not(Rule::Distinct);
            q.group = vec!["a".into()];
            q
        }
        _ => Q::of(vec![item("count(*)"), item("max(x)")], "k1"),
    };
    q.distinct = true;
    if r.one_in(2) {
        q.order = some_keys(r, q.items.len());
    }
    q.window = window(r);
    q
}

/// Sort keys that order nothing (section 8), each rule and beside it what must not drop.
fn keys(r: &mut Rng) -> Q {
    let base = || Q::of(vec![item("id"), item("x"), item("t"), item("a")], "k1");
    let mut q = match r.below(11) {
        // A fixed column, in its own collation and in another.
        0 => {
            let mut q = base().filter(&format!("x = {}", r.below(4)));
            q.order = vec![key(1), key(0)];
            q
        }
        1 => {
            let mut q = base().filter("t = 'a'");
            q.order = vec![key(2), key(0)];
            q
        }
        2 => {
            let mut q = base().filter("t = 'a'").not(Rule::Keys);
            q.order = vec![
                SortKey {
                    column: 2,
                    collate: Some("nocase"),
                    desc: false,
                },
                key(3),
            ];
            q
        }
        // A key again, and one of an earlier key's class.
        3 => {
            let mut q = base();
            q.order = vec![
                key(1),
                key(3),
                SortKey {
                    desc: true,
                    ..key(1)
                },
            ];
            q
        }
        4 => {
            let mut q = base().filter("x = a");
            q.order = vec![key(1), key(3), key(2)];
            q
        }
        // Past a key; and past a column that is none.
        5 => {
            let mut q = base();
            q.order = vec![key(0), key(1)];
            q
        }
        6 => {
            let mut q = base().not(Rule::Keys);
            q.order = vec![key(1), key(0)];
            q
        }
        // One row.
        7 => {
            let mut q = base().filter(&format!("id = {}", 1 + r.below(11)));
            q.order = vec![key(1), key(2)];
            q
        }
        // A grouping: its keys in order, and its second key alone.
        8 => {
            let mut q = Q::of(vec![item("a"), item("b"), item("count(*)")], "k1");
            q.group = vec!["a".into(), "b".into()];
            q.order = pick(r, &[vec![key(0), key(1), key(2)], vec![key(0)]]);
            q
        }
        9 => {
            let mut q = Q::of(vec![item("a"), item("b"), item("count(*)")], "k1").not(Rule::Keys);
            q.group = vec!["a".into(), "b".into()];
            q.order = vec![key(1)];
            q
        }
        // A join's rows past a key; a `SELECT DISTINCT`'s first items.
        _ => match r.below(3) {
            0 => {
                let mut q = Q::of(
                    vec![item("k1.id"), item("k2.y")],
                    "k1 LEFT JOIN k2 ON k2.k1_id = k1.id",
                );
                q.order = vec![key(0), key(1)];
                q
            }
            1 => {
                let mut q = Q::of(vec![item("x"), item("t")], "k1");
                q.distinct = true;
                q.order = vec![key(0), key(1)];
                q
            }
            _ => {
                let mut q = Q::of(vec![item("x"), item("t")], "k1").not(Rule::Keys);
                q.distinct = true;
                q.order = vec![key(1), key(0)];
                q
            }
        },
    };
    if q.not.is_empty() && r.one_in(4) {
        q.filter.push(k1_conjunct(r, "k1"));
    }
    q.window = window(r);
    q
}

/// What a subquery's holder does not read (section 9), and two subqueries alike (section
/// 10).
fn subqueries(r: &mut Rng) -> Q {
    let base = || Q::of(vec![item("id"), item("x")], "k1");
    let mut q = match r.below(14) {
        0 => base().filter(&format!(
            "EXISTS (SELECT DISTINCT k3.z FROM k3 WHERE k3.k1_id = k1.id ORDER BY k3.z{})",
            pick(
                r,
                &["", " LIMIT 1", " LIMIT 1 OFFSET 1", " LIMIT 2 OFFSET 0"]
            )
        )),
        1 => base().filter(
            "EXISTS (SELECT w FROM k3 WHERE k3.k1_id = k1.id UNION SELECT s FROM k2 \
             WHERE k2.k1_id = k1.id ORDER BY 1 + 0)",
        ),
        2 => base().filter("x IN (SELECT DISTINCT z FROM k3 ORDER BY z)"),
        3 => base()
            .filter("x IN (SELECT z FROM k3 WHERE z IS NOT NULL ORDER BY z LIMIT 2)")
            .not(Rule::Holder),
        4 => base().filter(
            "x NOT IN (SELECT z FROM k3 WHERE z IS NOT NULL UNION SELECT y FROM k2 \
             WHERE y IS NOT NULL)",
        ),
        5 => base().filter("x > ALL (SELECT DISTINCT z FROM k3 WHERE z IS NOT NULL ORDER BY z)"),
        6 => base().filter("(a, b) IN (SELECT DISTINCT z, z FROM k3 ORDER BY z)"),
        7 => Q::of(
            vec![
                item("id"),
                item("(SELECT k3.z FROM k3 WHERE k3.k1_id = k1.id AND k3.z = 1 ORDER BY k3.w)"),
            ],
            "k1",
        ),
        8 => Q::of(
            vec![
                item("id"),
                item("(SELECT DISTINCT k3.w FROM k3 WHERE k3.k1_id = k1.id)"),
            ],
            "k1",
        )
        .not(Rule::Holder),
        9 => {
            let mut q = Q::of(
                vec![item("d.z"), item("k1.id")],
                "(SELECT k1_id, z, w FROM k3 ORDER BY w) AS d JOIN k1 ON k1.id = d.k1_id",
            );
            q.order = some_keys(r, 2);
            q
        }
        10 => Q::of(vec![item("d.z")], "(SELECT z FROM k3 ORDER BY w) AS d").not(Rule::Holder),
        11 => {
            let mut q = Q::of(
                vec![item("d.z"), item("count(*)")],
                "(SELECT z, w FROM k3 ORDER BY w) AS d",
            )
            .not(Rule::Holder);
            q.group = vec!["d.z".into()];
            q
        }
        12 => base()
            .filter("x > (SELECT min(z) FROM k3)")
            .filter("a < (SELECT min(z) FROM k3) + 3"),
        _ => match r.below(2) {
            0 => base()
                .filter("x >= (SELECT min(z) FROM k3 WHERE k3.k1_id = k1.id)")
                .filter("a >= (SELECT min(z) FROM k3 WHERE k3.k1_id = k1.id)")
                .not(Rule::Shared),
            _ => base()
                .filter("t IN (SELECT w FROM k3)")
                .filter("t COLLATE nocase IN (SELECT w FROM k3)")
                .not(Rule::Shared),
        },
    };
    if q.order.is_empty() && q.not.is_empty() && r.one_in(2) {
        q.order = some_keys(r, q.items.len());
    }
    q.window = window(r);
    q
}

/// A `UNION` proved a `UNION ALL` (section 11), and arms that meet.
fn unions(r: &mut Rng) -> Q {
    let k = 2 + r.below(7);
    let arm = |items: Vec<Item>, from: &str, filter: Option<String>| {
        let mut q = Q::of(items, from);
        q.filter.extend(filter);
        q
    };
    let mut q = match r.below(8) {
        0 => {
            let mut q = arm(vec![item("'u'"), item("id")], "k1", None);
            q.arms
                .push(("UNION", arm(vec![item("'v'"), item("k1_id")], "k2", None)));
            q
        }
        1 => {
            let mut q = arm(vec![item("id"), item("x")], "k1", Some(format!("id < {k}")));
            q.arms.push((
                "UNION",
                arm(
                    vec![item("id"), item("x")],
                    "k1",
                    Some(format!("id >= {k}")),
                ),
            ));
            q
        }
        2 => {
            let mut q = arm(vec![item("id")], "k1", Some(format!("id <= {k}"))).not(Rule::UnionAll);
            q.arms.push((
                "UNION",
                arm(vec![item("id")], "k1", Some(format!("id >= {k}"))),
            ));
            q
        }
        3 => {
            let mut q = arm(vec![item("a")], "k1", Some("a < 3".into())).not(Rule::UnionAll);
            q.arms
                .push(("UNION", arm(vec![item("a")], "k1", Some("a > 3".into()))));
            q
        }
        4 => {
            let mut q = arm(vec![nocase("name")], "k1", Some("name < 'c'".into()));
            q.arms.push((
                "UNION",
                arm(vec![nocase("name")], "k1", Some("name > 'd'".into())),
            ));
            q
        }
        5 => {
            let mut q = arm(
                vec![item("name COLLATE binary")],
                "k1",
                Some("name < 'c'".into()),
            )
            .not(Rule::UnionAll);
            q.arms.push((
                "UNION",
                arm(vec![item("name")], "k1", Some("name > 'd'".into())),
            ));
            q
        }
        6 => {
            let mut q = arm(vec![item("1"), item("id")], "k1", None);
            q.arms
                .push(("UNION", arm(vec![item("2"), item("id")], "k1", None)));
            q.arms
                .push(("UNION ALL", arm(vec![item("3"), item("id")], "k1", None)));
            q
        }
        _ => {
            let mut first = arm(vec![item("a"), item("b")], "k1", Some("a < 3".into()));
            first.distinct = true;
            let mut second = arm(vec![item("a"), item("b")], "k1", Some("a > 3".into()));
            second.distinct = r.one_in(2);
            first.arms.push(("UNION", second));
            first
        }
    };
    if r.one_in(2) {
        q.order = some_keys(r, q.items.len());
    }
    q.window = window(r);
    q
}

/// An outer join whose table gives nothing (section 12), and those that give something.
fn dropped(r: &mut Rng) -> Q {
    let k1 = || vec![item("k1.id"), item("k1.x"), item("k1.a")];
    // Dropped once its sort key goes, after the join after it is made inner and its
    // division made to wait for its `ON` (the review of step 6).
    if r.one_in(10) {
        let mut q = Q::of(
            vec![item("k1.id"), item("k1.x")],
            "k1 LEFT JOIN k2 ON k2.k1_id = k1.id LEFT JOIN k2 AS q ON q.k1_id = k1.x \
             AND q.y <> 0",
        )
        .filter("10 / q.y > 0");
        q.order = vec![key(0)];
        q.extra = Some("k2.s");
        return q;
    }
    let mut q = match r.below(9) {
        0 => Q::of(k1(), "k1 LEFT JOIN k2 ON k2.k1_id = k1.id"),
        1 => Q::of(k1(), "k1 LEFT JOIN k3 ON k3.k1_id = k1.id").not(Rule::Dropped),
        2 => Q::of(k1(), "k1 LEFT JOIN k1 AS m ON m.a = k1.x").not(Rule::Dropped),
        3 => Q::of(k1(), "k1 LEFT JOIN k1 AS m ON m.a = k1.a AND m.b = k1.x"),
        4 => Q::of(
            k1(),
            "k1 LEFT JOIN (SELECT k1_id, count(*) AS n FROM k3 GROUP BY k1_id) AS c \
             ON c.k1_id = k1.id",
        ),
        5 => {
            let mut q = Q::of(
                vec![item("k1.a"), item("count(*)"), item("max(k1.x)")],
                "k1 LEFT JOIN k2 ON k2.k1_id = k1.id",
            );
            q.group = vec!["k1.a".into()];
            q.having = Some("count(*) > 1".into());
            q
        }
        6 => Q::of(
            vec![item("k1.id"), item("k3.z")],
            "k1 LEFT JOIN k2 ON k2.k1_id = k1.id JOIN k3 ON k3.k1_id = k1.id",
        ),
        7 => Q::of(
            vec![item("k1.id"), item("k3.z")],
            "k3 JOIN k1 ON k1.id = k3.k1_id LEFT JOIN k2 ON k2.k1_id = k1.id",
        ),
        _ => Q::of(
            vec![
                item("k1.id"),
                item("(SELECT max(k3.z) FROM k3 WHERE k3.z <= q.y)"),
            ],
            "k1 LEFT JOIN k2 ON k2.k1_id = k1.id JOIN k2 AS q ON q.k1_id = k1.id",
        ),
    };
    if q.not.is_empty() && r.one_in(3) {
        q.filter.push(k1_conjunct(r, "k1"));
    }
    if r.one_in(2) {
        q.order = some_keys(r, q.items.len());
    }
    q.window = window(r);
    q
}

/// An outer join made an inner one (section 13), and those the `WHERE` does not refuse.
fn inner(r: &mut Rng) -> Q {
    let two = || vec![item("k1.id"), item("k3.z")];
    let mut q = match r.below(8) {
        0 => Q::of(two(), "k1 LEFT JOIN k3 ON k3.k1_id = k1.id")
            .filter(&format!("k3.z > {}", r.below(3))),
        1 => Q::of(two(), "k1 LEFT JOIN k3 ON k3.k1_id = k1.id")
            .filter("k3.z IS NULL")
            .not(Rule::Inner),
        2 => Q::of(two(), "k1 LEFT JOIN k3 ON k3.k1_id = k1.id")
            .filter("coalesce(k3.z, 0) = 0")
            .not(Rule::Inner),
        // A conjunct that can fail waits for the `ON`, which refuses the rows it fails on.
        3 => Q::of(two(), "k1 LEFT JOIN k3 ON k3.k1_id = k1.id AND k3.z <> 0")
            .filter("k1.a / k3.z >= 1"),
        4 => Q::of(
            vec![item("k1.id"), item("k2.y"), item("k3.z")],
            "k1 LEFT JOIN k2 ON k2.k1_id = k1.id LEFT JOIN k3 ON k3.k1_id = k2.k1_id",
        )
        .filter("k3.z = 1"),
        5 => Q::of(two(), "k3 RIGHT JOIN k1 ON k3.k1_id = k1.id").filter("k3.z > 0"),
        6 => Q::of(
            vec![item("k2.y"), item("k3.z"), item("k1.id")],
            "k2 LEFT JOIN k3 ON k3.k1_id = k2.k1_id RIGHT JOIN k1 ON k1.id = k2.k1_id \
             AND k3.z > 0",
        )
        .not(Rule::Inner),
        _ => Q::of(two(), "k1 LEFT JOIN k3 ON k3.k1_id = k1.id")
            .filter("k3.w = 'a'")
            .filter("k1.x >= 0"),
    };
    if r.one_in(2) {
        q.order = some_keys(r, q.items.len());
    }
    q.window = window(r);
    q
}

/// The `WHERE` lent to an outer join's `ON` (section 14), and a table read across a `LEFT`
/// join (section 15).
fn lent(r: &mut Rng) -> Q {
    let mut q = match r.below(4) {
        0 => Q::of(
            vec![item("k1.id"), item("k3.z")],
            "k1 LEFT JOIN k3 ON k3.k1_id = k1.id",
        )
        .filter(&format!("k1.id = {}", 1 + r.below(8))),
        1 => Q::of(
            vec![item("k1.id"), item("k3.z")],
            "k1 LEFT JOIN k3 ON k3.k1_id = k1.id",
        )
        .filter(pick(
            r,
            &["k1.id IN (2, 3)", "k1.id > 5", "k1.id BETWEEN 2 AND 4"],
        )),
        2 => Q {
            lengths: Some(vec![100_000, 100_000, pick(r, &[1, 10, 100_000])]),
            ..Q::of(
                vec![item("k1.id"), item("k2.y"), item("k3.z")],
                "k1 LEFT JOIN k2 ON k2.k1_id = k1.id JOIN k3 ON k3.k1_id = k1.id",
            )
            .filter(&format!("k3.z = {}", r.below(3)))
        },
        _ => Q::of(
            vec![item("k1.id"), item("k2.y"), item("k3.w")],
            "k1 LEFT JOIN k2 ON k2.k1_id = k1.id, k3",
        )
        .filter("k3.k1_id = k1.x"),
    };
    if r.one_in(2) {
        q.order = some_keys(r, q.items.len());
    }
    q.window = window(r);
    q
}

/// The lines of section 5, each drawn to be asserted of a statement.
fn facts(r: &mut Rng) -> Q {
    let (q, line) = match r.below(6) {
        0 => (
            Q::of(vec![item("u"), item("x")], "k1")
                .filter(&format!("u > {}", r.below(4)))
                .filter("x IS NOT NULL"),
            "refused",
        ),
        1 => (
            Q::of(
                vec![item("k1.id"), item("k2.y")],
                "k1 LEFT JOIN k2 ON k2.k1_id = k1.id",
            ),
            "pinned",
        ),
        2 => (
            Q::of(
                vec![item("k2.k1_id"), item("k1.x")],
                "k1 JOIN k2 ON k2.k1_id = k1.id",
            ),
            "equal",
        ),
        3 => (
            Q::of(
                vec![item("k1.x"), item("k2.y")],
                "k1 JOIN k2 ON k2.k1_id = k1.id",
            )
            .filter(&format!("k1.id = {}", pick(r, &[1, 2, 4, 5, 7]))),
            "single",
        ),
        4 => (
            Q::of(vec![item("k1.x"), item("k2.y")], "k1, k2")
                .filter("k1.id = 2")
                .filter("k2.k1_id = 2"),
            "fixed",
        ),
        _ => {
            let mut q = Q::of(vec![item("t"), item("x")], "k1");
            q.distinct = true;
            (q, "distinct order")
        }
    };
    Q {
        line: Some(line),
        ..q
    }
}

/// Where the order of a block's rows reaches a value (the review), what must not go: a
/// `DISTINCT` in `FROM` under a grouping, whose groups show their first row; a sort two
/// blocks under one, the block between sorting by another column; a `DISTINCT` as an arm
/// of a plain `UNION` in `nocase`, and under such an arm, which keeps the first of rows
/// equal in it. Beside them, the shapes where the rules still fire.
fn ordered(r: &mut Rng) -> Q {
    let n = r.below(5);
    let union = |first: Q, second: &str| {
        let mut q = first;
        let arm = Q::of(vec![item(second)], "k4").filter(&format!("id > {n}"));
        q.arms.push(("UNION", arm));
        q
    };
    let mut q = match r.below(7) {
        0 => {
            let mut q = Q::of(
                vec![item("s.x"), nocase("s.name")],
                "(SELECT DISTINCT b, a, x, name FROM k1) s",
            )
            .not(Rule::Distinct);
            q.group = vec!["s.x".into()];
            q
        }
        1 => {
            let mut q = Q::of(
                vec![item("s.x"), nocase("s.name")],
                "(SELECT * FROM (SELECT b, x, name FROM k1 ORDER BY b) q ORDER BY q.x) s",
            )
            .not(Rule::Holder);
            q.group = vec!["s.x".into()];
            q
        }
        2 => {
            let mut first = Q::of(vec![item("s")], "k4").not(Rule::Distinct);
            first.distinct = true;
            union(first, "s COLLATE nocase")
        }
        3 => union(
            Q::of(vec![item("q.s")], "(SELECT DISTINCT s FROM k4) q").not(Rule::Distinct),
            "s COLLATE nocase",
        ),
        4 => {
            let mut first = Q::of(vec![item("s")], "k4");
            first.distinct = true;
            union(first, "s")
        }
        5 => Q::of(
            vec![item("s.x"), nocase("s.name")],
            "(SELECT * FROM (SELECT b, x, name FROM k1 ORDER BY b) q ORDER BY q.x) s",
        ),
        _ => Q::of(vec![item("s.x")], "(SELECT DISTINCT b, a, x FROM k1) s"),
    };
    if r.one_in(2) {
        q.order = some_keys(r, q.items.len());
    }
    q.window = window(r);
    q
}

fn draw(r: &mut Rng) -> Q {
    match r.below(11) {
        10 => ordered(r),
        0 => aggregates(r),
        1 => shown(r),
        2 => distinct(r),
        3 => distinct_more(r),
        4 => keys(r),
        5 => subqueries(r),
        6 => unions(r),
        7 => dropped(r),
        8 => match r.below(2) {
            0 => inner(r),
            _ => lent(r),
        },
        _ => facts(r),
    }
}

/// The reference's choices: every table scanned and held, the loops as written.
fn reference() -> Choices {
    Choices {
        reads: Reads::Held,
        order: LoopOrder::Written,
        ..Choices::default()
    }
}

/// Stage 1's rewrites alone, the loops as written.
fn conditions() -> Choices {
    Choices {
        rewrites: Rewrites::Conditions,
        order: LoopOrder::Written,
        ..Choices::default()
    }
}

/// The proofs, the loops as written.
fn written() -> Choices {
    Choices {
        order: LoopOrder::Written,
        ..Choices::default()
    }
}

/// What `text` gives, planned by `choices` and run at `factor`: its rows, or its
/// evaluation's error; and what each rule fired while it was planned.
fn rows(
    tx: &mut Tx<Sim>,
    text: &str,
    choices: &Choices,
    factor: u64,
) -> (Result<Vec<Vec<Value>>, Error>, [u64; RULES]) {
    let prepared = sql::prepare(text).unwrap();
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

/// Asserts the window rule (section 19): `got`, the rows a statement gave with its window,
/// are of the rows `all` it gives without it, as many as the window holds of them, in the
/// order of its sort keys.
#[track_caller]
fn assert_window(q: &Q, got: &[Vec<Value>], all: &[Vec<Value>], what: &str) {
    let (count, offset) = q.window.expect("a window");
    let want = (count as usize).min(all.len().saturating_sub(offset as usize));
    assert_eq!(got.len(), want, "{what}: {got:?} of {all:?}");
    let mut left = sorted(all);
    for row in got {
        let r = format!("{row:?}");
        let at = left.iter().position(|l| *l == r);
        let at = at.unwrap_or_else(|| panic!("{what}: {row:?} not of {all:?}"));
        left.remove(at);
    }
}

/// Asserts that `rows` come in the order of `q`'s sort keys.
#[track_caller]
fn assert_sorted(q: &Q, rows: &[Vec<Value>], what: &str) {
    for pair in rows.windows(2) {
        assert_ne!(
            q.compare(&pair[0], &pair[1]),
            Ordering::Greater,
            "{what}: out of order: {pair:?}"
        );
    }
}

#[derive(Debug, Default)]
struct Seen {
    statements: u64,
    reference_failed: u64,
    windows: u64,
    reordered: u64,
    chosen_failed: u64,
    /// The statements each rule fired on, in the order of `note::Rule`.
    fired: [u64; RULES],
    /// The statements each line of section 5 was asserted of.
    lines: std::collections::BTreeMap<&'static str, u64>,
}

#[test]
fn the_proofs_give_the_references_rows() {
    let (_c, _magoi, db) = setup_tables("sql_proof_oracle");
    let seed = std::env::var("PROOF_ORACLE_SEED")
        .ok()
        .and_then(|n| n.parse().ok());
    let mut rng = Rng::new(seed.unwrap_or(20_261_128));
    let count: usize = std::env::var("PROOF_ORACLE_N")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(700);
    let mut tx = db.begin().unwrap();
    tables(&mut tx);
    let mut facts = Facts::default();
    let mut seen = Seen::default();
    for _ in 0..count {
        let q = draw(&mut rng);
        let text = q.text(true);
        seen.statements += 1;
        seen.windows += u64::from(q.window.is_some());
        let (want, _) = rows(&mut tx, &text, &reference(), 0);
        let Ok(want) = want else {
            seen.reference_failed += 1;
            continue;
        };
        let before = (facts.not_null, facts.unique, facts.one_row, facts.order);
        check_known(&tx, &text, &want, true, &mut facts);
        let after = (facts.not_null, facts.unique, facts.one_row, facts.order);
        // A line counts where the fact it names is known of the statement and was
        // asserted of its rows: the first column never NULL past `x IS NOT NULL`; the first
        // column alone unique, a key of the join through the source pinned; one row; a
        // `SELECT DISTINCT`'s order.
        if let Some(line) = q.line {
            let prepared = sql::prepare(&text).unwrap();
            let bound = crate::sql::plan::bound_of(&tx, &prepared).unwrap();
            let known = crate::sql::plan::known::of(&bound.blocks);
            let asserted = match line {
                "refused" => known.not_null[1] && after.0 > before.0,
                "pinned" | "equal" => {
                    (known.unique.iter()).any(|set| set.len() == 1 && set[0].0 == 0)
                        && after.1 > before.1
                }
                "single" | "fixed" => known.one_row && after.2 > before.2,
                _ => !known.order.is_empty() && after.3 > before.3,
            };
            *seen.lines.entry(line).or_default() += u64::from(asserted);
        }
        let all = match q.window {
            Some(_) => rows(&mut tx, &q.text(false), &reference(), 0).0.ok(),
            None => Some(want.clone()),
        };
        // The sets of rows, and the window's rule, against the reference.
        let as_the_reference = |got: &[Vec<Value>], what: &str| {
            assert_sorted(&q, got, what);
            match (q.window, &all) {
                (None, _) => assert_eq!(sorted(got), sorted(&want), "{what}"),
                (Some(_), Some(all)) => assert_window(&q, got, all, what),
                (Some((count, _)), None) => assert!(got.len() as u64 <= count, "{what}"),
            }
        };
        let mut fired = [0; RULES];
        for factor in [0, WALK_FACTOR, u64::MAX] {
            let (stage_1, _) = rows(&mut tx, &text, &conditions(), factor);
            let what = format!("{text}, under Conditions at {factor}");
            let stage_1 = stage_1.unwrap_or_else(|e| panic!("{what}: {e:?}"));
            as_the_reference(&stage_1, &what);
            let (on, f) = rows(&mut tx, &text, &written(), factor);
            fired = f;
            let what = format!("{text}, with the proofs at {factor}");
            let on = on.unwrap_or_else(|e| panic!("{what}: failed where the reference ran: {e:?}"));
            as_the_reference(&on, &what);
            let reordered = REORDER.iter().any(|&r| fired[r as usize] > 0)
                || (fired[Rule::Holder as usize] > 0 && text.contains("FROM (SELECT"));
            if !reordered {
                assert_eq!(on, stage_1, "{what}: another sequence than Conditions'");
            } else if factor == 0 {
                seen.reordered += 1;
            }
        }
        // The loops as the planner chooses them: the rows wherever both run. What fired
        // there counts too: a table is read across a `LEFT` join (section 15) only where
        // the loops are chosen.
        let lengths = Choices {
            lengths: q.lengths.clone(),
            ..Choices::default()
        };
        let (chosen, also) = rows(&mut tx, &text, &lengths, WALK_FACTOR);
        match chosen {
            Ok(got) => as_the_reference(&got, &format!("{text}, the loops chosen")),
            Err(_) => seen.chosen_failed += 1,
        }
        for (f, a) in fired.iter_mut().zip(also) {
            *f += a;
        }
        for (s, f) in seen.fired.iter_mut().zip(fired) {
            *s += u64::from(f > 0);
        }
        for rule in &q.not {
            if BUILT.contains(rule) {
                assert_eq!(fired[*rule as usize], 0, "{text}: {rule:?} fired");
            }
        }
    }
    eprintln!("proof_oracle: {seen:?}");
    assert!(
        seen.statements as usize == count && seen.windows > 0,
        "{seen:?}"
    );
    for rule in BUILT {
        assert!(
            seen.fired[*rule as usize] > 0,
            "{rule:?} fired on none: {seen:?}"
        );
    }
    for line in [
        "refused",
        "pinned",
        "equal",
        "single",
        "fixed",
        "distinct order",
    ] {
        assert!(
            seen.lines.get(line).is_some_and(|&n| n > 0),
            "{line} asserted of none: {seen:?}"
        );
    }
    facts.require("proof_oracle", &["not null", "unique", "one row", "order"]);
}
