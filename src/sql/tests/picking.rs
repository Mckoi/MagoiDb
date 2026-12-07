//! Picking an index (`docs/index-picking-plan.md`, sections 3, 4 and 6): which access
//! the planner makes for a `WHERE`, read from the plan's `Debug` form, whose `access`
//! a helper cuts out. Each form of section 3 that is usable and each that is not; a
//! constant on the left; a parameter, and a NULL one; each line of the rule and each
//! tie; the collations; an index the handle cannot open; a dropped column and an added
//! one; a table made, given rows and given an index in one transaction; a system table;
//! and `create_plan` reading no index.

use super::support::{Sim, model_err, query, run, run_committed, setup_tables};
use crate::collections::AsciiCaseInsensitive;
use crate::model::tables::{self, Collations, Column, Db, Tx, Type, Value};
use crate::sql::{self, Params};

/// The plan's `Debug` form for `text` with `params`: the rule's on these short tables,
/// `index::candidates`' first, which every plan pinned here, as before the counts plan, holds
/// to be the rule's pick of before it (`docs/sql-counts-plan.md`, section 12); but for one
/// of `the_rule`'s, whose candidates are all unique whole keys and so picked by cost
/// (`docs/sql-heuristics-plan.md`, section 5), which that test reads by the rule too.
#[track_caller]
fn plan_with(tx: &Tx<Sim>, text: &str, params: &Params) -> String {
    let prepared = sql::prepare(text).unwrap();
    match sql::create_plan(tx, &prepared, params) {
        Ok(plan) => format!("{plan:?}"),
        Err(err) => panic!("{text}: {err:?}"),
    }
}

/// The `access` of a plan's `Debug` form.
fn access(debug: &str) -> &str {
    let start = debug.find(", access: ").expect("an access") + ", access: ".len();
    let end = debug.find(", filter: ").expect("a filter");
    &debug[start..end]
}

/// The `filter` of a plan's `Debug` form.
fn filter(debug: &str) -> &str {
    let start = debug.find(", filter: ").expect("a filter") + ", filter: ".len();
    let end = debug.find(", output: ").expect("the outputs");
    &debug[start..end]
}

/// The index the plan of `SELECT * FROM <table> WHERE <where_text>` reads, or `scan`.
#[track_caller]
fn picked(tx: &Tx<Sim>, table: &str, where_text: &str) -> String {
    let debug = plan_with(
        tx,
        &format!("SELECT * FROM {table} WHERE {where_text}"),
        &Params::new(),
    );
    let access = access(&debug);
    if access == "Scan" {
        return "scan".into();
    }
    let rest = access.strip_prefix("Index { index: \"").expect("an index");
    rest[..rest.find('"').unwrap()].to_string()
}

/// One range of an index on one column, as the `Debug` form shows it.
fn one(index: &str, from: &str, to: &str) -> String {
    format!(
        "Index {{ index: \"{index}\", ranges: [Range {{ from: {from}, to: {to} }}], ids: Any }}"
    )
}

const SCHEMA: &[&str] = &[
    "CREATE TABLE t (id INTEGER PRIMARY KEY, c INTEGER, d INTEGER, s TEXT, \
     n TEXT COLLATE nocase, r REAL, o BOOLEAN, x BLOB)",
    "CREATE INDEX t_c ON t (c)",
    "CREATE INDEX t_s ON t (s)",
    "CREATE INDEX t_n ON t (n)",
    "CREATE INDEX t_r ON t (r)",
    "CREATE INDEX t_o ON t (o)",
    "CREATE INDEX t_x ON t (x)",
];

fn make(db: &Db<Sim>, statements: &[&str]) {
    let mut tx = db.begin().unwrap();
    for text in statements {
        run(&mut tx, text).unwrap();
    }
    tx.commit().unwrap();
}

/// Each usable form of section 3, and the ranges it gives.
#[test]
fn each_usable_form_and_its_ranges() {
    let (_c, _magoi, db) = setup_tables("sql_picking_forms");
    make(&db, SCHEMA);
    let tx = db.begin().unwrap();
    let null = "Excluded([Null])";
    let five = "[Integer(5)]";
    let cases: &[(&str, String)] = &[
        (
            "c = 5",
            one(
                "t_c",
                &format!("Included({five})"),
                &format!("Included({five})"),
            ),
        ),
        (
            "5 = c",
            one(
                "t_c",
                &format!("Included({five})"),
                &format!("Included({five})"),
            ),
        ),
        ("c < 5", one("t_c", null, &format!("Excluded({five})"))),
        ("c <= 5", one("t_c", null, &format!("Included({five})"))),
        (
            "c > 5",
            one("t_c", &format!("Excluded({five})"), "Unbounded"),
        ),
        (
            "c >= 5",
            one("t_c", &format!("Included({five})"), "Unbounded"),
        ),
        // A constant on the left, the operator reversed.
        ("5 > c", one("t_c", null, &format!("Excluded({five})"))),
        ("5 >= c", one("t_c", null, &format!("Included({five})"))),
        (
            "5 < c",
            one("t_c", &format!("Excluded({five})"), "Unbounded"),
        ),
        (
            "5 <= c",
            one("t_c", &format!("Included({five})"), "Unbounded"),
        ),
        (
            "c IS NULL",
            one("t_c", "Included([Null])", "Included([Null])"),
        ),
        ("c IS NOT NULL", one("t_c", null, "Unbounded")),
        (
            "c > 1 AND c < 5",
            one(
                "t_c",
                "Excluded([Integer(1)])",
                &format!("Excluded({five})"),
            ),
        ),
        // Folded constants.
        (
            "c = 2 + 3",
            one(
                "t_c",
                &format!("Included({five})"),
                &format!("Included({five})"),
            ),
        ),
        (
            "c = -5",
            one("t_c", "Included([Integer(-5)])", "Included([Integer(-5)])"),
        ),
        (
            "id = 5",
            one(
                "t_pkey",
                &format!("Included({five})"),
                &format!("Included({five})"),
            ),
        ),
        (
            "s = 'a'",
            one("t_s", "Included([Text(\"a\")])", "Included([Text(\"a\")])"),
        ),
        (
            "s = 'a' COLLATE binary",
            one("t_s", "Included([Text(\"a\")])", "Included([Text(\"a\")])"),
        ),
        (
            "n = 'a'",
            one("t_n", "Included([Text(\"a\")])", "Included([Text(\"a\")])"),
        ),
        (
            "n COLLATE nocase = 'a'",
            one("t_n", "Included([Text(\"a\")])", "Included([Text(\"a\")])"),
        ),
        (
            "'a' COLLATE nocase = n",
            one("t_n", "Included([Text(\"a\")])", "Included([Text(\"a\")])"),
        ),
        (
            "r = 1.5",
            one("t_r", "Included([Real(1.5)])", "Included([Real(1.5)])"),
        ),
        (
            "o = TRUE",
            one(
                "t_o",
                "Included([Boolean(true)])",
                "Included([Boolean(true)])",
            ),
        ),
        (
            "x = x'01'",
            one("t_x", "Included([Blob([1])])", "Included([Blob([1])])"),
        ),
        // An `OR` of one column, an `IN` (`docs/sql-conditions-plan.md`, section 5).
        (
            "c = 1 OR c = 2",
            concat!(
                "Index { index: \"t_c\", ranges: [Range { from: Included([Integer(1)]), ",
                "to: Included([Integer(1)]) }, Range { from: Included([Integer(2)]), ",
                "to: Included([Integer(2)]) }], ids: Any }"
            )
            .to_string(),
        ),
        // A BOOLEAN column (`docs/sql-conditions-plan.md`, section 7).
        (
            "o",
            one(
                "t_o",
                "Included([Boolean(true)])",
                "Included([Boolean(true)])",
            ),
        ),
        (
            "NOT o",
            one(
                "t_o",
                "Included([Boolean(false)])",
                "Included([Boolean(false)])",
            ),
        ),
        (
            "o IS TRUE",
            one(
                "t_o",
                "Included([Boolean(true)])",
                "Included([Boolean(true)])",
            ),
        ),
        (
            "o IS FALSE",
            one(
                "t_o",
                "Included([Boolean(false)])",
                "Included([Boolean(false)])",
            ),
        ),
        (
            "o IS NOT TRUE",
            concat!(
                "Index { index: \"t_o\", ranges: [Range { from: Included([Null]), ",
                "to: Included([Null]) }, Range { from: Included([Boolean(false)]), ",
                "to: Included([Boolean(false)]) }], ids: Any }"
            )
            .to_string(),
        ),
        (
            "o IS NOT FALSE",
            concat!(
                "Index { index: \"t_o\", ranges: [Range { from: Included([Null]), ",
                "to: Included([Null]) }, Range { from: Included([Boolean(true)]), ",
                "to: Included([Boolean(true)]) }], ids: Any }"
            )
            .to_string(),
        ),
    ];
    for (where_text, want) in cases {
        let debug = plan_with(
            &tx,
            &format!("SELECT * FROM t WHERE {where_text}"),
            &Params::new(),
        );
        assert_eq!(access(&debug), want, "{where_text}");
        assert_eq!(filter(&debug), "None", "{where_text}");
    }
    // A parameter is its value; a NULL one gives no bound.
    let text = "SELECT * FROM t WHERE c = ?";
    let debug = plan_with(&tx, text, &Params::positional([Value::Integer(5)]));
    assert_eq!(access(&debug), cases[0].1);
    let debug = plan_with(&tx, text, &Params::positional([Value::Null]));
    assert_eq!(access(&debug), "Scan");
}

/// The forms that use no index: the scan, with the whole filter.
#[test]
fn the_forms_that_are_not_usable() {
    let (_c, _magoi, db) = setup_tables("sql_picking_not_usable");
    make(&db, SCHEMA);
    let tx = db.begin().unwrap();
    let cases = [
        "c <> 5",
        "NOT c = 5",
        "NOT (c > 5)",
        "c = d",
        "c + 0 = 5",
        "c = d + 1",
        "CAST(c AS INTEGER) = 5",
        "c = NULL",
        "NULL = c",
        "c < NULL",
        "c = 1 / 0",
        "c NOT BETWEEN 1 AND 2",
        "c NOT IN (1, 2)",
        "d = 5",
        "s COLLATE nocase = 'a'",
        "n = 'a' COLLATE binary",
        "n COLLATE binary = 'a'",
        "NOT (o IS TRUE)",
        "TRUE",
        "NULL",
    ];
    for where_text in cases {
        let debug = plan_with(
            &tx,
            &format!("SELECT * FROM t WHERE {where_text}"),
            &Params::new(),
        );
        assert_eq!(access(&debug), "Scan", "{where_text}");
        assert!(filter(&debug).starts_with("Some("), "{where_text}: {debug}");
    }
    // An `OR` whose arms an index takes each is read through its parts
    // (`docs/sql-new-reads-plan.md`, section 11), the `OR` left in the filter whole.
    let debug = plan_with(
        &tx,
        "SELECT * FROM t WHERE c IS NULL OR c = 1",
        &Params::new(),
    );
    assert!(access(&debug).starts_with("Merged("), "{debug}");
    assert!(filter(&debug).starts_with("Some("), "{debug}");
    // `c = 1 / 0` stays to fail where a row reaches it, and no row does.
    assert!(query(&mut db.begin().unwrap(), "SELECT * FROM t WHERE c = 1 / 0").is_empty());
}

/// What leaves the filter: the conjuncts the ranges answer, every bound on the range's
/// column among them. The rest stay, in the order written.
#[test]
fn the_filter_left() {
    let (_c, _magoi, db) = setup_tables("sql_picking_filter");
    make(&db, SCHEMA);
    let tx = db.begin().unwrap();
    let plan = |w: &str| plan_with(&tx, &format!("SELECT * FROM t WHERE {w}"), &Params::new());
    let c = |op: &str, k: i64| {
        format!("Compare {{ op: {op}, left: Column(1), right: Const(Integer({k})), by: Index(None)")
    };
    let d = |op: &str, k: i64| {
        format!("Compare {{ op: {op}, left: Column(2), right: Const(Integer({k})), by: Index(None)")
    };
    // One conjunct left.
    let debug = plan("c = 5 AND d = 1");
    assert!(
        filter(&debug).starts_with(&format!("Some({}", d("Eq", 1))),
        "{debug}"
    );
    // Several, in the order written, around the one taken.
    let debug = plan("d = 1 AND c = 5 AND d > 0");
    let f = filter(&debug);
    assert!(
        f.starts_with(&format!(
            "Some(Logical {{ op: And, operands: [{}",
            d("Eq", 1)
        )),
        "{f}"
    );
    assert!(f.contains(&d("Gt", 0)) && !f.contains(&c("Eq", 5)), "{f}");
    // The tightest bounds, an excluded one tighter than an included one of the same
    // value; the looser ones leave too, since the ranges hold them.
    let debug = plan("c > 1 AND c >= 3 AND c < 9 AND c <= 9");
    assert_eq!(
        access(&debug),
        one("t_c", "Included([Integer(3)])", "Excluded([Integer(9)])")
    );
    assert_eq!(filter(&debug), "None");
    let debug = plan("c >= 3 AND c > 3 AND c IS NOT NULL");
    assert_eq!(
        access(&debug),
        one("t_c", "Excluded([Integer(3)])", "Unbounded")
    );
    assert_eq!(filter(&debug), "None");
    let debug = plan("c >= 3 AND 3 <= c");
    assert_eq!(
        access(&debug),
        one("t_c", "Included([Integer(3)])", "Unbounded")
    );
    assert_eq!(filter(&debug), "None");
    // What else is written stays, in the order written, around the bounds.
    let debug = plan("d = 1 AND c > 1 AND c < 9 AND d > 0");
    let f = filter(&debug);
    assert!(
        f.starts_with(&format!(
            "Some(Logical {{ op: And, operands: [{}",
            d("Eq", 1)
        )),
        "{f}"
    );
    assert!(f.contains(&d("Gt", 0)) && !f.contains(&c("Gt", 1)), "{f}");
    // A column with points has them met (`docs/sql-conditions-plan.md`, section 6): its
    // bounds cut them and leave the filter, whichever comes first; of two points
    // conjuncts, the values both hold, none here, and both leave.
    for w in ["c = 5 AND c > 1", "c > 1 AND c = 5"] {
        let debug = plan(w);
        assert_eq!(
            access(&debug),
            one("t_c", "Included([Integer(5)])", "Included([Integer(5)])")
        );
        assert_eq!(filter(&debug), "None", "{w}");
    }
    let debug = plan("c = 5 AND c = 6");
    assert_eq!(
        access(&debug),
        "Index { index: \"t_c\", ranges: [], ids: Any }"
    );
    assert_eq!(filter(&debug), "None");
    // Bounds that cross need nothing.
    let debug = plan("c > 5 AND c < 3");
    assert_eq!(
        access(&debug),
        one("t_c", "Excluded([Integer(5)])", "Excluded([Integer(3)])")
    );
    assert_eq!(filter(&debug), "None");
}

/// The ranges of an index, as the `Debug` form shows them: each `(from, to)`.
fn several(index: &str, ranges: &[(&str, &str)]) -> String {
    let ranges: Vec<String> = ranges
        .iter()
        .map(|(from, to)| format!("Range {{ from: {from}, to: {to} }}"))
        .collect();
    format!(
        "Index {{ index: \"{index}\", ranges: [{}], ids: Any }}",
        ranges.join(", ")
    )
}

/// `BETWEEN` and `IN` (section 3), the points of an `IN` kept once and in the index's
/// order, several ranges of two columns, and the limit of 64.
#[test]
fn between_in_and_several_ranges() {
    let (_c, _magoi, db) = setup_tables("sql_picking_between_in");
    let mut schema = SCHEMA.to_vec();
    schema.extend([
        "CREATE TABLE p (a INTEGER, b INTEGER, c INTEGER)",
        "CREATE INDEX p_ab ON p (a, b)",
        "CREATE TABLE q (a INTEGER, b INTEGER, c INTEGER)",
        "CREATE INDEX q_abc ON q (a, b, c)",
    ]);
    make(&db, &schema);
    let tx = db.begin().unwrap();
    let plan =
        |t: &str, w: &str| plan_with(&tx, &format!("SELECT * FROM {t} WHERE {w}"), &Params::new());
    let int = |k: i64| format!("[Integer({k})]");
    let point = |k: &str| (format!("Included({k})"), format!("Included({k})"));
    let points = |index: &str, keys: &[String]| {
        let pairs: Vec<(String, String)> = keys.iter().map(|k| point(k)).collect();
        let refs: Vec<(&str, &str)> = pairs
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        several(index, &refs)
    };
    let cases: Vec<(&str, &str, String, &str)> = vec![
        (
            "t",
            "c BETWEEN 1 AND 5",
            one("t_c", "Included([Integer(1)])", "Included([Integer(5)])"),
            "None",
        ),
        (
            "t",
            "c BETWEEN 5 AND 1",
            one("t_c", "Included([Integer(5)])", "Included([Integer(1)])"),
            "None",
        ),
        (
            "t",
            "c IN (3, 1, 2)",
            points("t_c", &[int(1), int(2), int(3)]),
            "None",
        ),
        ("t", "c IN (1, 1)", points("t_c", &[int(1)]), "None"),
        ("t", "c IN (1, NULL)", points("t_c", &[int(1)]), "None"),
        ("t", "c IN (2)", points("t_c", &[int(2)]), "None"),
        ("t", "c IN ()", several("t_c", &[]), "None"),
        ("t", "c IN (NULL)", several("t_c", &[]), "None"),
        ("t", "c IN (NULL, NULL)", several("t_c", &[]), "None"),
        (
            "t",
            "n IN ('a', 'A', 'b')",
            points("t_n", &["[Text(\"a\")]".into(), "[Text(\"b\")]".into()]),
            "None",
        ),
        (
            "t",
            "s IN ('b', 'B', 'a')",
            points(
                "t_s",
                &[
                    "[Text(\"B\")]".into(),
                    "[Text(\"a\")]".into(),
                    "[Text(\"b\")]".into(),
                ],
            ),
            "None",
        ),
        // Several ranges of two columns, in the index's order.
        (
            "p",
            "b IN (4, 3) AND a IN (2, 1)",
            points(
                "p_ab",
                &[
                    "[Integer(1), Integer(3)]".into(),
                    "[Integer(1), Integer(4)]".into(),
                    "[Integer(2), Integer(3)]".into(),
                    "[Integer(2), Integer(4)]".into(),
                ],
            ),
            "None",
        ),
        (
            "p",
            "a IN (2, 1) AND b > 5",
            several(
                "p_ab",
                &[
                    (
                        "Excluded([Integer(1), Integer(5)])",
                        "Included([Integer(1)])",
                    ),
                    (
                        "Excluded([Integer(2), Integer(5)])",
                        "Included([Integer(2)])",
                    ),
                ],
            ),
            "None",
        ),
        (
            "p",
            "a = 1 AND b < 5",
            several(
                "p_ab",
                &[(
                    "Excluded([Integer(1), Null])",
                    "Excluded([Integer(1), Integer(5)])",
                )],
            ),
            "None",
        ),
        (
            "p",
            "a IS NULL AND b BETWEEN 2 AND 3",
            several(
                "p_ab",
                &[(
                    "Included([Null, Integer(2)])",
                    "Included([Null, Integer(3)])",
                )],
            ),
            "None",
        ),
    ];
    for (t, w, want, left) in &cases {
        let debug = plan(t, w);
        assert_eq!(access(&debug), want, "{w}");
        assert_eq!(filter(&debug), *left, "{w}");
    }
    // Not usable: `NOT`, a NULL bound, an element not a constant, one element in
    // another collation.
    for w in [
        "c NOT BETWEEN 1 AND 5",
        "c BETWEEN NULL AND 5",
        "c BETWEEN 1 AND NULL",
        "c BETWEEN 1 AND d",
        "c BETWEEN d AND 5",
        "c NOT IN (1, 2)",
        "c IN (1, d)",
        "s IN ('a', 'b' COLLATE nocase)",
        "s COLLATE nocase IN ('a', 'b')",
        "n IN ('a', 'b' COLLATE binary)",
        "1 BETWEEN c AND 5",
        "1 IN (c, d)",
        // The two bounds of a `BETWEEN` each in its own order: one written collation
        // other than the column's keeps it out, on either bound.
        "s BETWEEN 'a' AND 'B' COLLATE nocase",
        "s BETWEEN 'a' COLLATE nocase AND 'B'",
        "n BETWEEN 'a' AND 'B' COLLATE binary",
        "n BETWEEN 'a' COLLATE binary AND 'B'",
    ] {
        assert_eq!(access(&plan("t", w)), "Scan", "{w}");
    }
    // A `BETWEEN` leaves the filter whether or not its bounds were the tightest:
    // every bound on the range's column does.
    let cases = [
        (
            "c BETWEEN 1 AND 10 AND c < 5",
            "Included([Integer(1)])",
            "Excluded([Integer(5)])",
        ),
        (
            "c BETWEEN 1 AND 10 AND c BETWEEN 2 AND 8",
            "Included([Integer(2)])",
            "Included([Integer(8)])",
        ),
        (
            "c BETWEEN 1 AND 8 AND c BETWEEN 2 AND 10",
            "Included([Integer(2)])",
            "Included([Integer(8)])",
        ),
        (
            "c BETWEEN 1 AND 10 AND c >= 1",
            "Included([Integer(1)])",
            "Included([Integer(10)])",
        ),
    ];
    for (w, from, to) in cases {
        let debug = plan("t", w);
        assert_eq!(access(&debug), one("t_c", from, to), "{w}");
        assert_eq!(filter(&debug), "None", "{w}");
    }
    // A bound on a column with points cuts them and leaves (`docs/sql-conditions-plan.md`,
    // section 6): `a > 0` beside `a = 1`, as the bounds on `b` do.
    let debug = plan(
        "p",
        "a = 1 AND a > 0 AND b > 2 AND b BETWEEN 1 AND 9 AND b >= 3",
    );
    assert_eq!(
        access(&debug),
        several(
            "p_ab",
            &[(
                "Included([Integer(1), Integer(3)])",
                "Included([Integer(1), Integer(9)])"
            )]
        )
    );
    assert_eq!(filter(&debug), "None", "{debug}");
    // Every points conjunct of a column is met, an `IN` or not.
    let debug = plan("t", "c IN (1, 2) AND c = 2");
    assert_eq!(access(&debug), points("t_c", &[int(2)]));
    assert_eq!(filter(&debug), "None", "{debug}");
    // The limit: 64 ranges, and past it the `IN` is not taken and the walk stops.
    let list = |n: i64| {
        (1..=n)
            .map(|k| k.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let ranges_of = |debug: &str| access(debug).matches("Range {").count();
    assert_eq!(ranges_of(&plan("t", &format!("c IN ({})", list(64)))), 64);
    assert_eq!(access(&plan("t", &format!("c IN ({})", list(65)))), "Scan");
    // Equal points count once toward it.
    assert_eq!(
        ranges_of(&plan("t", &format!("c IN ({}, {})", list(64), list(64)))),
        64
    );
    let debug = plan("p", &format!("a IN ({}) AND b IN ({})", list(8), list(8)));
    assert_eq!((ranges_of(&debug), filter(&debug)), (64, "None"));
    let debug = plan("p", &format!("a IN ({}) AND b IN ({})", list(8), list(9)));
    assert_eq!(ranges_of(&debug), 8);
    assert!(
        filter(&debug).starts_with("Some(In { operand: Column(1)"),
        "{debug}"
    );
    let debug = plan("p", &format!("a IN ({}) AND b > 2", list(64)));
    assert_eq!((ranges_of(&debug), filter(&debug)), (64, "None"));
    // Past the limit on a column that is not the index's last, the walk stops there:
    // nothing after it is taken, and it all stays in the filter.
    let debug = plan("q", &format!("a IN ({}) AND b = 5", list(65)));
    assert_eq!(access(&debug), "Scan", "{debug}");
    let debug = plan("q", &format!("a = 1 AND b IN ({}) AND c = 3", list(65)));
    assert_eq!(access(&debug), points("q_abc", &[int(1)]), "{debug}");
    let f = filter(&debug);
    assert!(
        f.starts_with("Some(Logical { op: And, operands: [In { operand: Column(1)"),
        "{f}"
    );
    assert!(
        f.contains("Compare { op: Eq, left: Column(2), right: Const(Integer(3))"),
        "{f}"
    );
    drop(tx);
    // The same queries give the scan's rows.
    let mut tx = db.begin().unwrap();
    let q = tx.table("q").unwrap().unwrap();
    for a in 1..=2 {
        for b in 0..70 {
            for c in 3..=4 {
                tx.insert(&q, &[a, b, c].map(Value::Integer)).unwrap();
            }
        }
    }
    for w in [
        format!("a IN ({}) AND b = 5", list(65)),
        format!("a = 1 AND b IN ({}) AND c = 3", list(65)),
        format!("a IN ({}) AND b IN (5, 6) AND c > 3", list(65)),
    ] {
        let through = query(&mut tx, &format!("SELECT a, b, c FROM q WHERE {w}"));
        let scanned = query(
            &mut tx,
            &format!("SELECT a, b, c FROM q WHERE ({w}) OR FALSE"),
        );
        let sorted = |mut rows: Vec<Vec<Value>>| {
            rows.sort_by_key(|r| format!("{r:?}"));
            rows
        };
        assert!(!scanned.is_empty(), "{w}");
        assert_eq!(sorted(through), sorted(scanned), "{w}");
    }
}

/// An INTEGER column against a REAL, and a REAL column against an INTEGER (section 5):
/// the constant's cut in the column's order.
#[test]
fn an_integer_against_a_real() {
    let (_c, _magoi, db) = setup_tables("sql_picking_numbers");
    make(&db, SCHEMA);
    let tx = db.begin().unwrap();
    let null = "Excluded([Null])";
    let none = "Index { index: \"t_c\", ranges: [], ids: Any }";
    let cases: &[(&str, String)] = &[
        ("c = 1.5", none.to_string()),
        ("c = -0.0", none.to_string()),
        (
            "c = 2.0",
            one("t_c", "Included([Integer(2)])", "Included([Integer(2)])"),
        ),
        ("c > 1.5", one("t_c", "Excluded([Integer(1)])", "Unbounded")),
        ("1.5 < c", one("t_c", "Excluded([Integer(1)])", "Unbounded")),
        (
            "c >= 1.5",
            one("t_c", "Excluded([Integer(1)])", "Unbounded"),
        ),
        (
            "c >= -1.5",
            one("t_c", "Included([Integer(-1)])", "Unbounded"),
        ),
        ("c < -0.5", one("t_c", null, "Excluded([Integer(0)])")),
        ("c <= -0.0", one("t_c", null, "Excluded([Integer(0)])")),
        ("c < 0.0", one("t_c", null, "Excluded([Integer(0)])")),
        ("c <= 2.0", one("t_c", null, "Included([Integer(2)])")),
        (
            "c < 1e300",
            one("t_c", null, &format!("Included([Integer({})])", i64::MAX)),
        ),
        (
            "c > -1e300",
            one(
                "t_c",
                &format!("Included([Integer({})])", i64::MIN),
                "Unbounded",
            ),
        ),
        (
            "c BETWEEN 0.5 AND 2.5",
            one("t_c", "Excluded([Integer(0)])", "Included([Integer(2)])"),
        ),
        (
            "c IN (2, 1.5, 1.0)",
            several(
                "t_c",
                &[
                    ("Included([Integer(1)])", "Included([Integer(1)])"),
                    ("Included([Integer(2)])", "Included([Integer(2)])"),
                ],
            ),
        ),
        (
            "r = 5",
            one("t_r", "Included([Real(5.0)])", "Included([Real(5.0)])"),
        ),
        ("r > 5", one("t_r", "Excluded([Real(5.0)])", "Unbounded")),
        (
            "r = 0",
            one("t_r", "Included([Real(0.0)])", "Included([Real(0.0)])"),
        ),
        // 2^53 + 1, just above the REAL 2^53.
        (
            "r = 9007199254740993",
            "Index { index: \"t_r\", ranges: [], ids: Any }".to_string(),
        ),
        (
            "r < 9007199254740993",
            one("t_r", null, "Included([Real(9007199254740992.0)])"),
        ),
        (
            "r >= 9007199254740993",
            one("t_r", "Excluded([Real(9007199254740992.0)])", "Unbounded"),
        ),
        (
            "r IN (1, 2.5)",
            several(
                "t_r",
                &[
                    ("Included([Real(1.0)])", "Included([Real(1.0)])"),
                    ("Included([Real(2.5)])", "Included([Real(2.5)])"),
                ],
            ),
        ),
    ];
    for (where_text, want) in cases {
        let debug = plan_with(
            &tx,
            &format!("SELECT * FROM t WHERE {where_text}"),
            &Params::new(),
        );
        assert_eq!(access(&debug), want, "{where_text}");
        assert_eq!(filter(&debug), "None", "{where_text}");
    }
}

/// Each line of section 6's rule, and each tie broken by the next.
#[test]
fn the_rule() {
    let (_c, _magoi, db) = setup_tables("sql_picking_rule");
    make(
        &db,
        &[
            // A unique index with points on every column, over more points.
            "CREATE TABLE u1 (a INTEGER, b INTEGER)",
            "CREATE INDEX u1_ab ON u1 (a, b)",
            "CREATE UNIQUE INDEX u1_a ON u1 (a)",
            // Two such: more points.
            "CREATE TABLE u2 (a INTEGER, b INTEGER)",
            "CREATE UNIQUE INDEX u2_a ON u2 (a)",
            "CREATE UNIQUE INDEX u2_ab ON u2 (a, b)",
            // A unique index without points on every column counts as any other.
            "CREATE TABLE u3 (a INTEGER, b INTEGER, c INTEGER)",
            "CREATE UNIQUE INDEX u3_ab ON u3 (a, b)",
            "CREATE INDEX u3_ac ON u3 (a, c)",
            // The range on the next column: both bounds, then one, then none.
            "CREATE TABLE g (a INTEGER, b INTEGER, c INTEGER, e INTEGER)",
            "CREATE INDEX g_ab ON g (a, b)",
            "CREATE INDEX g_ac ON g (a, c)",
            "CREATE INDEX g_ae ON g (a, e)",
            // Fewer columns.
            "CREATE TABLE f (a INTEGER, b INTEGER, c INTEGER)",
            "CREATE INDEX f_abc ON f (a, b, c)",
            "CREATE INDEX f_ab ON f (a, b)",
            "CREATE INDEX f_a ON f (a)",
            // The order defined.
            "CREATE TABLE o (a INTEGER)",
            "CREATE INDEX o_1 ON o (a)",
            "CREATE INDEX o_2 ON o (a)",
        ],
    );
    let tx = db.begin().unwrap();
    let cases = [
        ("u1", "a = 1 AND b = 2", "u1_a"),
        ("u1", "a = 1", "u1_a"),
        ("u1", "a > 1", "u1_a"),
        ("u2", "a = 1 AND b = 2", "u2_ab"),
        ("u2", "a = 1", "u2_a"),
        ("u2", "a = 1 AND b > 2", "u2_a"),
        ("u3", "a = 1 AND c = 2", "u3_ac"),
        ("u3", "a = 1 AND b = 2", "u3_ab"),
        ("u3", "a = 1", "u3_ab"),
        ("g", "a = 1 AND b > 2 AND c > 1 AND c < 5", "g_ac"),
        ("g", "a = 1 AND b > 2 AND e IS NOT NULL", "g_ab"),
        ("g", "a = 1 AND e < 2", "g_ae"),
        ("g", "a = 1", "g_ab"),
        // More columns with points before the better range: `g_ab` has two points and
        // no range, `g_ac` one point and both bounds.
        ("g", "a = 1 AND b = 2 AND c > 1 AND c < 5", "g_ab"),
        ("g", "b = 1", "scan"),
        ("f", "a = 1", "f_a"),
        ("f", "a = 1 AND b = 2", "f_ab"),
        ("f", "a = 1 AND b = 2 AND c = 3", "f_abc"),
        ("f", "a = 1 AND b = 2 AND c > 3", "f_abc"),
        ("f", "a > 1", "f_a"),
        ("o", "a = 1", "o_1"),
        ("o", "a > 0", "o_1"),
    ];
    for (table, where_text, want) in cases {
        assert_eq!(
            picked_by_rule(&tx, table, where_text),
            want,
            "{table}: {where_text}"
        );
        // As chosen, the same. Where every candidate is a unique whole key, which has a
        // number of its own, the table is picked by cost (`docs/sql-heuristics-plan.md`,
        // section 5): on the empty `u2`, `u2_a`'s search of one INTEGER column and
        // `u2_ab`'s of two each cost 11, a value's rows no more than the table's, and the
        // first of equal costs is the rule's (`searches::unique_keys_by_the_length` has a
        // `u2` of 100 rows).
        assert_eq!(
            picked(&tx, table, where_text),
            want,
            "{table}: {where_text}"
        );
    }
}

/// The index the rule picks for `SELECT * FROM <table> WHERE <where_text>`, or `scan`.
#[track_caller]
fn picked_by_rule(tx: &Tx<Sim>, table: &str, where_text: &str) -> String {
    let text = format!("SELECT * FROM {table} WHERE {where_text}");
    let choices = crate::sql::plan::Choices {
        pick: Some(crate::sql::plan::Pick::Rule),
        ..Default::default()
    };
    let debug = format!("{:?}", super::support::plan_with(tx, &text, &choices));
    let access = access(&debug);
    if access == "Scan" {
        return "scan".into();
    }
    let rest = access.strip_prefix("Index { index: \"").expect("an index");
    rest[..rest.find('"').unwrap()].to_string()
}

/// An index is picked by its columns' own collations; one the handle cannot open is
/// passed over, and the query is a scan, which runs.
#[test]
fn an_index_the_handle_cannot_open() {
    let (_c, _magoi, db) = setup_tables("sql_picking_open");
    make(
        &db,
        &[
            "CREATE TABLE h (i INTEGER, n TEXT COLLATE nocase)",
            "CREATE INDEX h_in ON h (i, n)",
        ],
    );
    let mut tx = db.begin().unwrap();
    let table = tx.table("h").unwrap().unwrap();
    for (i, n) in [(1, "a"), (1, "B"), (2, "c")] {
        tx.insert(&table, &[Value::Integer(i), Value::text(n)])
            .unwrap();
    }
    tx.commit().unwrap();
    let tx = db.begin().unwrap();
    assert_eq!(picked(&tx, "h", "i = 1"), "h_in");
    let lacking = Db::with_collations(db.partition(), Collations::new().without("nocase")).unwrap();
    let mut tx = lacking.begin().unwrap();
    assert_eq!(picked(&tx, "h", "i = 1"), "scan");
    assert_eq!(
        query(&mut tx, "SELECT i FROM h WHERE i = 1"),
        [[Value::Integer(1)], [Value::Integer(1)]]
    );
}

/// The known limit (section 6): a handle that has a collation's name but not the prefix
/// function the index was built with picks the index, and the query fails where a scan
/// would run. The plan is made all the same: `create_plan` opens no index.
#[test]
fn create_plan_opens_no_index() {
    let (_c, _magoi, db) = setup_tables("sql_picking_no_prefix");
    let mut tx = db.begin().unwrap();
    let table = tx
        .create_table(&tables::TableDef {
            name: "p",
            columns: &[Column::new("n", Type::Text).collate("nocase")],
            indexes: &[tables::Index::new("p_n", &["n"]).with_prefix()],
        })
        .unwrap();
    tx.insert(&table, &[Value::text("a")]).unwrap();
    tx.commit().unwrap();
    let no_prefix = Collations::new().with("nocase", AsciiCaseInsensitive);
    let handle = Db::with_collations(db.partition(), no_prefix).unwrap();
    let mut tx = handle.begin().unwrap();
    assert_eq!(picked(&tx, "p", "n = 'A'"), "p_n");
    let err = model_err(run(&mut tx, "SELECT n FROM p WHERE n = 'A'"));
    assert!(
        matches!(err, tables::Error::NoCollation(ref name) if name == "nocase"),
        "{err:?}"
    );
    // An `OR` an index takes no arm of is a scan, and runs. (One whose arms the index takes
    // is read through it, `docs/sql-new-reads-plan.md`, section 11, and fails when its plan
    // is made: `an_or_read_through_an_index_it_cannot_open`.)
    assert_eq!(
        query(&mut tx, "SELECT n FROM p WHERE n LIKE '%a' OR n IS NULL").len(),
        1
    );
}

/// The known limit (section 6) for an `OR` whose arms the index takes, read through it
/// (`docs/sql-new-reads-plan.md`, section 11): the plan reads the table's length to weigh
/// that read (`Tx::index_len`, which opens the table and so the index), whether or not
/// it counts the parts, so the plan fails where `n = 'A'`'s is made and its run fails.
#[test]
fn an_or_read_through_an_index_it_cannot_open() {
    use crate::sql::plan::{Choices, Counts};
    let (_c, _magoi, db) = setup_tables("sql_picking_no_prefix_or");
    let mut tx = db.begin().unwrap();
    let table = tx
        .create_table(&tables::TableDef {
            name: "p",
            columns: &[Column::new("n", Type::Text).collate("nocase")],
            indexes: &[tables::Index::new("p_n", &["n"]).with_prefix()],
        })
        .unwrap();
    tx.insert(&table, &[Value::text("a")]).unwrap();
    tx.commit().unwrap();
    let no_prefix = Collations::new().with("nocase", AsciiCaseInsensitive);
    let handle = Db::with_collations(db.partition(), no_prefix).unwrap();
    let mut tx = handle.begin().unwrap();
    let text = "SELECT n FROM p WHERE n < 'b' OR n > 'x'";
    let prepared = sql::prepare(text).unwrap();
    let lacking =
        |err: &tables::Error| matches!(err, tables::Error::NoCollation(name) if name == "nocase");

    // The length the plan reads opens the index.
    let table = tx.table("p").unwrap().unwrap();
    let err = tx.index_len(&table, "p_n").unwrap_err();
    assert!(tables::Error::of(&err).is_some_and(lacking), "{err:?}");

    // So the plan fails, its parts counted or not, and as `execute` plans it.
    for counts in [Counts::Never, Counts::Always] {
        let choices = Choices {
            counts: Some(counts),
            ..Choices::default()
        };
        let err = model_err(sql::create_plan_with(
            &tx,
            &prepared,
            &Params::new(),
            &choices,
        ));
        assert!(lacking(&err), "{counts:?}: {err:?}");
    }
    let err = model_err(sql::create_plan(&tx, &prepared, &Params::new()));
    assert!(lacking(&err), "{err:?}");
    let err = model_err(run(&mut tx, text));
    assert!(lacking(&err), "{err:?}");

    // Where the plan reads no length, it is made, and the run fails (`n = 'A'`, above).
    let single = sql::prepare("SELECT n FROM p WHERE n < 'b'").unwrap();
    sql::create_plan(&tx, &single, &Params::new()).unwrap();
}

/// A dropped column and an added one: an index column is found by its stored name
/// among the live columns, at its new position.
#[test]
fn a_dropped_column_and_an_added_one() {
    let (_c, _magoi, db) = setup_tables("sql_picking_alter");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE d (a INTEGER, b TEXT, c INTEGER)").unwrap();
    run(&mut tx, "CREATE INDEX d_c ON d (c)").unwrap();
    let table = tx.table("d").unwrap().unwrap();
    for (a, c) in [(1, 10), (2, 20)] {
        let row = [Value::Integer(a), Value::text("x"), Value::Integer(c)];
        tx.insert(&table, &row).unwrap();
    }
    let table = tx.drop_column(&table, "b").unwrap();
    let table = tx
        .add_column(&table, &Column::new("e", Type::Integer), &Value::Integer(7))
        .unwrap();
    tx.insert(&table, &[3, 30, 8].map(Value::Integer)).unwrap();
    run(&mut tx, "CREATE INDEX d_e ON d (e)").unwrap();
    assert_eq!(picked(&tx, "d", "c = 20"), "d_c");
    assert_eq!(picked(&tx, "d", "e = 7"), "d_e");
    assert_eq!(
        query(&mut tx, "SELECT a FROM d WHERE c = 20"),
        [[Value::Integer(2)]]
    );
    assert_eq!(
        query(&mut tx, "SELECT a FROM d WHERE e = 7"),
        [[Value::Integer(1)], [Value::Integer(2)]]
    );
    assert_eq!(
        query(&mut tx, "SELECT a, c FROM d WHERE e > 7"),
        [[3, 30].map(Value::Integer)]
    );
    tx.commit().unwrap();
}

/// A table made, given rows and given an index in one transaction reads through the
/// index before its commit; a system table is always scanned.
#[test]
fn a_table_made_and_indexed_in_one_transaction() {
    let (_c, _magoi, db) = setup_tables("sql_picking_one_tx");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE w (a INTEGER, b TEXT)").unwrap();
    let table = tx.table("w").unwrap().unwrap();
    for a in 0..20 {
        tx.insert(
            &table,
            &[Value::Integer(a % 5), Value::text(format!("r{a}"))],
        )
        .unwrap();
    }
    run(&mut tx, "CREATE INDEX w_a ON w (a)").unwrap();
    assert_eq!(picked(&tx, "w", "a = 3"), "w_a");
    let rows = query(&mut tx, "SELECT b FROM w WHERE a = 3");
    let want: Vec<Vec<Value>> = [3, 8, 13, 18]
        .map(|a| vec![Value::text(format!("r{a}"))])
        .into();
    assert_eq!(rows, want);
    assert_eq!(picked(&tx, "system.tables", "name = 'w'"), "scan");
    assert_eq!(picked(&tx, "system.indexes", "name = 'w_a'"), "scan");
    tx.commit().unwrap();
    run_committed(&db, "DROP TABLE w").unwrap();
}

/// A `LIKE` (`docs/sql-functions-plan.md`, section 10): the access of each form from
/// the plan's `Debug` form, and the filter left, which keeps the `LIKE` wherever its
/// stem's range is read.
#[test]
fn a_like_and_its_range() {
    let (_c, _magoi, db) = setup_tables("sql_picking_like");
    make(&db, SCHEMA);
    make(
        &db,
        &[
            "CREATE TABLE u (k INTEGER, s TEXT)",
            "CREATE INDEX u_ks ON u (k, s)",
        ],
    );
    let tx = db.begin().unwrap();
    let plan =
        |w: &str, params: &Params| plan_with(&tx, &format!("SELECT * FROM t WHERE {w}"), params);
    let text = |s: &str| format!("[Text({s:?})]");
    let range = |index: &str, from: &str, to: &str| {
        one(
            index,
            &format!("Included({})", text(from)),
            &format!("Excluded({})", text(to)),
        )
    };
    let none = Params::new();
    let cases: Vec<(&str, Params, String)> = vec![
        ("s LIKE 'ann%'", Params::new(), range("t_s", "ann", "ano")),
        // `nocase`'s end is made from the stem in lower case.
        ("n LIKE 'ANN%'", Params::new(), range("t_n", "ANN", "ano")),
        ("n LIKE '@%'", Params::new(), range("t_n", "@", "A")),
        // The stem stops at the first wildcard.
        ("s LIKE 'a_c%'", Params::new(), range("t_s", "a", "b")),
        ("s LIKE 'ab%c'", Params::new(), range("t_s", "ab", "ac")),
        // A pattern with no wildcard reads its stem's range, not a point.
        ("s LIKE 'ann'", Params::new(), range("t_s", "ann", "ano")),
        // An escaped wildcard is a literal of the stem.
        (
            "s LIKE 'a!%b%' ESCAPE '!'",
            Params::new(),
            range("t_s", "a%b", "a%c"),
        ),
        // A parameter is a constant when the plan is made.
        (
            "s LIKE ?",
            Params::positional([Value::text("x%")]),
            range("t_s", "x", "y"),
        ),
        // A written `COLLATE` of the column's own.
        (
            "s COLLATE binary LIKE 'a%'",
            Params::new(),
            range("t_s", "a", "b"),
        ),
        (
            "n LIKE 'a%' COLLATE nocase",
            Params::new(),
            range("t_n", "a", "b"),
        ),
        // A stem with no end: from the stem up.
        (
            "s LIKE '\u{10FFFF}%'",
            Params::new(),
            one(
                "t_s",
                &format!("Included({})", text("\u{10FFFF}")),
                "Unbounded",
            ),
        ),
    ];
    for (w, params, want) in &cases {
        let debug = plan(w, params);
        assert_eq!(access(&debug), want, "{w}");
        assert!(
            filter(&debug).starts_with("Some(Like {"),
            "{w}: the LIKE stays: {debug}"
        );
    }
    // No stem, `NOT LIKE`, another collation, a pattern not read when the plan is made:
    // a scan, the `LIKE` in the filter.
    let scans = [
        "s LIKE '%son'",
        "s LIKE '_nn%'",
        "s LIKE ''",
        "s LIKE '%'",
        "s NOT LIKE 'a%'",
        "NOT s LIKE 'a%'",
        "s COLLATE nocase LIKE 'a%'",
        "n LIKE 'a%' COLLATE binary",
        "s LIKE NULL",
        "s LIKE s",
        "s LIKE concat('a', s)",
        "s LIKE 'a!' ESCAPE '!'",
        "s LIKE 'a%' ESCAPE s",
        "lower(s) LIKE 'a%'",
        "'abc' LIKE s",
    ];
    for w in scans {
        let debug = plan(w, &none);
        assert_eq!(access(&debug), "Scan", "{w}");
        assert!(filter(&debug).starts_with("Some("), "{w}: {debug}");
    }
    // Two stems an `OR` holds are read through two parts (`docs/sql-new-reads-plan.md`,
    // section 11), the `OR` left in the filter.
    let debug = plan("s LIKE 'a%' OR s LIKE 'b%'", &none);
    assert!(access(&debug).starts_with("Merged("), "{debug}");
    assert!(filter(&debug).starts_with("Some("), "{debug}");
    let debug = plan("s LIKE ?", &Params::positional([Value::Null]));
    assert_eq!(access(&debug), "Scan");
    // No index holds a function of a column; a call of constants folds, and does.
    assert_eq!(picked(&tx, "t", "lower(s) = 'ann'"), "scan");
    let debug = plan("s = lower(?)", &Params::positional([Value::text("ANN")]));
    assert_eq!(
        access(&debug),
        one(
            "t_s",
            "Included([Text(\"ann\")])",
            "Included([Text(\"ann\")])"
        )
    );
    // Beside points on an earlier column: one range on the next.
    let debug = plan_with(&tx, "SELECT * FROM u WHERE k = 1 AND s LIKE 'ab%'", &none);
    assert_eq!(
        access(&debug),
        one(
            "u_ks",
            "Included([Integer(1), Text(\"ab\")])",
            "Excluded([Integer(1), Text(\"ac\")])"
        )
    );
    assert!(filter(&debug).starts_with("Some(Like {"), "{debug}");
    // Beside a comparison on the same column: the tightest bounds; the comparison
    // leaves the filter whether it is tighter or looser, the `LIKE` stays.
    for w in ["s LIKE 'a%' AND s >= 'ab'", "s >= 'ab' AND s LIKE 'a%'"] {
        let debug = plan(w, &none);
        assert_eq!(access(&debug), range("t_s", "ab", "b"), "{w}");
        assert!(filter(&debug).starts_with("Some(Like {"), "{w}: {debug}");
        assert!(!filter(&debug).contains("Compare"), "{w}: {debug}");
    }
    let debug = plan("s LIKE 'ab%' AND s > 'a' AND s < 'z'", &none);
    assert_eq!(access(&debug), range("t_s", "ab", "ac"));
    assert!(filter(&debug).starts_with("Some(Like {"), "{debug}");
    assert!(!filter(&debug).contains("Compare"), "{debug}");
    // Points on the column come first, and the key of a unique index before a range.
    let debug = plan("s LIKE 'ann%' AND s = 'annie'", &none);
    assert_eq!(
        access(&debug),
        one(
            "t_s",
            "Included([Text(\"annie\")])",
            "Included([Text(\"annie\")])"
        )
    );
    assert!(filter(&debug).starts_with("Some(Like {"), "{debug}");
    assert_eq!(picked(&tx, "t", "s LIKE 'ann%' AND id = 5"), "t_pkey");
    // A collation with no end function: the `LIKE` runs by the filter alone.
    let no_end = Collations::new().with("nocase", AsciiCaseInsensitive);
    let no_end = Db::with_collations(db.partition(), no_end).unwrap();
    let tx = no_end.begin().unwrap();
    let debug = plan_with(&tx, "SELECT * FROM t WHERE n LIKE 'a%'", &none);
    assert_eq!(access(&debug), "Scan");
    let debug = plan_with(&tx, "SELECT * FROM t WHERE s LIKE 'a%'", &none);
    assert_eq!(access(&debug), range("t_s", "a", "b"));
}

/// A stem's range reads the rows a scan gives, through each collation: the value made a
/// call, which no index answers, for the scan.
#[test]
fn a_like_reads_the_scans_rows() {
    let (_c, _magoi, db) = setup_tables("sql_picking_like_rows");
    make(&db, SCHEMA);
    let mut tx = db.begin().unwrap();
    let values = [
        "Ann", "ann", "anna", "annie", "Bob", "@x", "[x", "`x", "a", "ano", "A_c", "a%",
    ];
    for (i, s) in values.iter().enumerate() {
        let text = format!("INSERT INTO t (id, s, n) VALUES ({i}, '{s}', '{s}')");
        run(&mut tx, &text).unwrap();
    }
    run(&mut tx, "INSERT INTO t (id) VALUES (99)").unwrap();
    let patterns = [
        "ann%", "ANN%", "a%", "@%", "ann", "a_n%", "anna%", "`%", "b%", "A!_%", "a!%",
    ];
    for (column, collation) in [("s", "binary"), ("n", "nocase")] {
        for pattern in patterns {
            let escape = if pattern.contains('!') {
                " ESCAPE '!'"
            } else {
                ""
            };
            let like = format!("{column} LIKE '{pattern}'{escape}");
            let indexed = format!("SELECT id FROM t WHERE {like} ORDER BY id");
            let scanned = format!(
                "SELECT id FROM t WHERE concat({column}, '') COLLATE {collation} \
                 LIKE '{pattern}'{escape} ORDER BY id"
            );
            assert_ne!(picked(&tx, "t", &like), "scan", "{like}");
            assert_eq!(access(&plan_with(&tx, &scanned, &Params::new())), "Scan");
            assert_eq!(
                query(&mut tx, &indexed),
                query(&mut tx, &scanned),
                "{indexed}"
            );
        }
    }
}

/// A `WHERE` that names a column's alias (`docs/sql-subqueries-plan.md`, section 5) is
/// answered by the index the column's own name would be: the plan is the same, spans
/// aside.
#[test]
fn an_alias_in_a_where_is_answered_as_its_column() {
    let (_c, _magoi, db) = setup_tables("sql_picking_alias");
    make(
        &db,
        &[
            "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b TEXT)",
            "CREATE INDEX t_a ON t (a)",
            "INSERT INTO t VALUES (1, 5, 'x'), (2, 6, 'y')",
        ],
    );
    let tx = db.begin().unwrap();
    for (aliased, written) in [
        (
            "SELECT id AS k FROM t WHERE k = 5",
            "SELECT id AS k FROM t WHERE id = 5",
        ),
        (
            "SELECT a AS k, b FROM t WHERE k BETWEEN 1 AND 5 AND b = 'x'",
            "SELECT a AS k, b FROM t WHERE a BETWEEN 1 AND 5 AND b = 'x'",
        ),
    ] {
        let plan = |text: &str| {
            let prepared = sql::prepare(text).unwrap();
            super::joins::without_spans(&sql::create_plan(&tx, &prepared, &Params::new()).unwrap())
        };
        assert_eq!(plan(aliased), plan(written), "{aliased}");
        assert!(!access(&plan_with(&tx, aliased, &Params::new())).starts_with("Scan"));
    }
}
