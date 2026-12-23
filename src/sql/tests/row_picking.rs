//! Reading through an index by a row (`docs/sql-row-values-plan.md`, section 7,
//! `row_picking`): a row bound's range from the plan's `Debug` form for each operator and
//! each row of section 7's table, and whether its conjunct leaves the filter; a bound of
//! one value on the same column, tighter and looser; an index of fewer columns, of more,
//! and of the columns in another order; points before it; keyset paging read in the
//! index's order, page after page; under a write; at a join's first table and a held
//! one. Each against the rows of the same statement on `u`, a table of no index.

use super::joins::{given, sorted};
use super::support::{Sim, query, query_with, rows_with, run, setup_tables};
use crate::model::tables::{Tx, Value};
use crate::sql::exec::{note, run_with};
use crate::sql::plan::Reads;
use crate::sql::{self, Params};

/// The plan's `Debug` form for `text` with `params`.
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

/// Whether a plan's `Debug` form keeps a filter.
fn filtered(debug: &str) -> bool {
    !debug.contains(", filter: None")
}

/// One range of `index`, as the `Debug` form shows it, its ids `Any`.
fn one(index: &str, from: &str, to: &str) -> String {
    format!(
        "Index {{ index: \"{index}\", ranges: [Range {{ from: {from}, to: {to} }}], ids: Any }}"
    )
}

#[track_caller]
fn exec(tx: &mut Tx<Sim>, text: &str) {
    if let Err(err) = run(tx, text) {
        panic!("{text}: {err:?}");
    }
}

/// `t (id, a, b, c, r, s)` with an index on `(a, b)`, and `u` the same with no index;
/// their rows every pair of `a` in 0 to 4 and `b` in 0 to 4 or NULL, and `a` NULL.
fn setup(tx: &mut Tx<Sim>) {
    for table in ["t", "u"] {
        exec(
            tx,
            &format!(
                "CREATE TABLE {table} (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, \
                 c INTEGER, r REAL, s TEXT)"
            ),
        );
    }
    exec(tx, "CREATE INDEX t_ab ON t (a, b)");
    let mut rows = Vec::new();
    let mut id = 0;
    for a in ["NULL", "0", "1", "2", "3", "4"] {
        for b in ["NULL", "0", "1", "2", "3", "4"] {
            id += 1;
            rows.push(format!("({id}, {a}, {b}, {id}, {id}.5, 's{id}')"));
        }
    }
    for table in ["t", "u"] {
        exec(
            tx,
            &format!("INSERT INTO {table} VALUES {}", rows.join(", ")),
        );
    }
}

/// The rows of `SELECT id FROM <table> WHERE <filter>` on `t` and on `u`, the same.
#[track_caller]
fn same_rows(tx: &mut Tx<Sim>, filter: &str) -> Vec<Vec<Value>> {
    let a = query(tx, &format!("SELECT id FROM t WHERE {filter} ORDER BY id"));
    let b = query(tx, &format!("SELECT id FROM u WHERE {filter} ORDER BY id"));
    assert_eq!(a, b, "{filter}");
    a
}

#[test]
fn each_row_of_the_table_of_section_7() {
    let (_c, _magoi, db) = setup_tables("sql_row_picking_bounds");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let int = |i: i64| format!("Integer({i})");
    let key = |values: &[&str]| format!("[{}]", values.join(", "));
    let (i1, i2, i3, i4) = (int(1), int(2), int(3), int(4));
    // The conjunct, its range on `t_ab`, and whether it stays in the filter.
    let cases: Vec<(&str, String, String, bool)> = vec![
        // Every pair in the key: excluded for `>` and `<`, included for `>=` and `<=`;
        // a lower bound leaves the filter, an upper one stays.
        (
            "(a, b) > (1, 2)",
            format!("Excluded({})", key(&[&i1, &i2])),
            "Unbounded".into(),
            false,
        ),
        (
            "(a, b) >= (1, 2)",
            format!("Included({})", key(&[&i1, &i2])),
            "Unbounded".into(),
            false,
        ),
        (
            "(a, b) < (3, 4)",
            "Excluded([Null])".into(),
            format!("Excluded({})", key(&[&i3, &i4])),
            true,
        ),
        (
            "(a, b) <= (3, 4)",
            "Excluded([Null])".into(),
            format!("Included({})", key(&[&i3, &i4])),
            true,
        ),
        // A constant on either side.
        (
            "(1, 2) < (a, b)",
            format!("Excluded({})", key(&[&i1, &i2])),
            "Unbounded".into(),
            false,
        ),
        (
            "(3, 4) >= (a, b)",
            "Excluded([Null])".into(),
            format!("Included({})", key(&[&i3, &i4])),
            true,
        ),
        // A NULL constant ends the key: after, or before, every entry that starts with
        // it.
        (
            "(a, b) >= (1, NULL)",
            format!("Excluded({})", key(&[&i1])),
            "Unbounded".into(),
            false,
        ),
        (
            "(a, b) > (1, NULL)",
            format!("Excluded({})", key(&[&i1])),
            "Unbounded".into(),
            false,
        ),
        (
            "(a, b) <= (3, NULL)",
            "Excluded([Null])".into(),
            format!("Excluded({})", key(&[&i3])),
            true,
        ),
        // A constant between two values of the column's type: the bound its cut gives,
        // `b > 2.5` after 2, so from the key (1, 2), excluded, which is from (1, 3).
        (
            "(a, b) > (1, 2.5)",
            format!("Excluded({})", key(&[&i1, &i2])),
            "Unbounded".into(),
            false,
        ),
        (
            "(a, b) <= (1, 2.5)",
            "Excluded([Null])".into(),
            format!("Included({})", key(&[&i1, &i2])),
            true,
        ),
        (
            "(a, b) >= (1.5, 7)",
            format!("Excluded({})", key(&[&i1])),
            "Unbounded".into(),
            false,
        ),
    ];
    for (conjunct, from, to, stays) in &cases {
        let text = format!("SELECT * FROM t WHERE {conjunct}");
        let debug = plan_with(&tx, &text, &Params::new());
        assert_eq!(access(&debug), one("t_ab", from, to), "{conjunct}");
        assert_eq!(filtered(&debug), *stays, "{conjunct}: {debug}");
        same_rows(&mut tx, conjunct);
    }
    // The first constant NULL: no row, nothing read.
    let debug = plan_with(
        &tx,
        "SELECT * FROM t WHERE (a, b) > (NULL, 1)",
        &Params::new(),
    );
    assert_eq!(
        access(&debug),
        "Index { index: \"t_ab\", ranges: [], ids: Any }"
    );
    assert!(same_rows(&mut tx, "(a, b) > (NULL, 1)").is_empty());
    // A parameter is a constant.
    let params = Params::positional([Value::Integer(1), Value::Integer(2)]);
    let debug = plan_with(&tx, "SELECT * FROM t WHERE (a, b) > (?, ?)", &params);
    assert_eq!(
        access(&debug),
        one(
            "t_ab",
            &format!("Excluded({})", key(&[&i1, &i2])),
            "Unbounded"
        )
    );
    // A value that is not a constant: not usable.
    let debug = plan_with(&tx, "SELECT * FROM t WHERE (a, b) > (1, c)", &Params::new());
    assert_eq!(access(&debug), "Scan", "{debug}");
    let debug = plan_with(&tx, "SELECT * FROM t WHERE (a, c) > (b, 1)", &Params::new());
    assert_eq!(access(&debug), "Scan", "{debug}");
    // A pair out of its column's order ends the key, included, and the conjunct stays:
    // on `(a, s)` alone, since on `(a, b)` the bound of `[1]` would rank the same.
    exec(&mut tx, "DROP INDEX t_ab");
    exec(&mut tx, "CREATE INDEX t_as ON t (a, s)");
    let conjunct = "(a, s) > (1, 's9' COLLATE nocase)";
    let debug = plan_with(
        &tx,
        &format!("SELECT * FROM t WHERE {conjunct}"),
        &Params::new(),
    );
    assert_eq!(
        access(&debug),
        one("t_as", &format!("Included({})", key(&[&i1])), "Unbounded")
    );
    assert!(filtered(&debug));
    same_rows(&mut tx, conjunct);
    // The first pair out of its order: no key, not usable.
    exec(&mut tx, "CREATE INDEX t_s ON t (s)");
    let debug = plan_with(
        &tx,
        "SELECT * FROM t WHERE (s, a) > ('s9' COLLATE nocase, 1)",
        &Params::new(),
    );
    assert_eq!(access(&debug), "Scan", "{debug}");
}

#[test]
fn bounds_of_one_value_and_of_a_row_on_one_column() {
    let (_c, _magoi, db) = setup_tables("sql_row_picking_tighter");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let range = |tx: &mut Tx<Sim>, conjuncts: &str| {
        let debug = plan_with(
            tx,
            &format!("SELECT * FROM t WHERE {conjuncts}"),
            &Params::new(),
        );
        same_rows(tx, conjuncts);
        (access(&debug).to_string(), filtered(&debug))
    };
    // The tighter of a row bound and a bound of one value, as places in the index's
    // order; every lower bound on the column answered, but an upper row bound's.
    for (conjuncts, from, to, stays) in [
        (
            "a > 2 AND (a, b) > (1, 2)",
            "Excluded([Integer(2)])",
            "Unbounded",
            false,
        ),
        (
            "a > 0 AND (a, b) > (1, 2)",
            "Excluded([Integer(1), Integer(2)])",
            "Unbounded",
            false,
        ),
        (
            "a >= 1 AND (a, b) > (1, 2)",
            "Excluded([Integer(1), Integer(2)])",
            "Unbounded",
            false,
        ),
        (
            "(a, b) > (1, 2) AND a > 1",
            "Excluded([Integer(1)])",
            "Unbounded",
            false,
        ),
        (
            "(a, b) >= (1, NULL) AND a > 1",
            "Excluded([Integer(1)])",
            "Unbounded",
            false,
        ),
        (
            "(a, b) > (1, 2) AND (a, b) < (3, 4)",
            "Excluded([Integer(1), Integer(2)])",
            "Excluded([Integer(3), Integer(4)])",
            true,
        ),
        (
            "(a, b) BETWEEN (1, 2) AND (3, 4)",
            "Included([Integer(1), Integer(2)])",
            "Included([Integer(3), Integer(4)])",
            true,
        ),
        (
            "a < 3 AND (a, b) < (3, 4)",
            "Excluded([Null])",
            "Excluded([Integer(3)])",
            true,
        ),
        (
            "a < 9 AND (a, b) <= (3, 4)",
            "Excluded([Null])",
            "Included([Integer(3), Integer(4)])",
            true,
        ),
    ] {
        let (got, filter) = range(&mut tx, conjuncts);
        assert_eq!(got, one("t_ab", from, to), "{conjuncts}");
        assert_eq!(filter, stays, "{conjuncts}");
    }
    // With an upper row bound only it stays; the bound of one value beside it leaves.
    let debug = plan_with(
        &tx,
        "SELECT * FROM t WHERE a < 9 AND (a, b) <= (3, 4)",
        &Params::new(),
    );
    assert!(
        debug.contains("filter: Some(Row(Compare { op: LtEq"),
        "{debug}"
    );
}

#[test]
fn indexes_of_other_shapes() {
    let (_c, _magoi, db) = setup_tables("sql_row_picking_shapes");
    let mut tx = db.begin().unwrap();
    for table in ["t", "u"] {
        exec(
            &mut tx,
            &format!(
                "CREATE TABLE {table} (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, c INTEGER)"
            ),
        );
        exec(
            &mut tx,
            &format!(
                "INSERT INTO {table} VALUES (1, 1, 2, 3), (2, 1, 3, NULL), (3, 2, 1, 1), \
                 (4, NULL, 2, 2), (5, 2, NULL, 5), (6, 1, 2, 4)"
            ),
        );
    }
    let debug = |tx: &Tx<Sim>, conjunct: &str| {
        plan_with(
            tx,
            &format!("SELECT * FROM t WHERE {conjunct}"),
            &Params::new(),
        )
    };
    // An index of fewer columns: the key cut to its column, included, and the conjunct
    // stays.
    exec(&mut tx, "CREATE INDEX t_a ON t (a)");
    let d = debug(&tx, "(a, b) > (1, 2)");
    assert_eq!(
        access(&d),
        one("t_a", "Included([Integer(1)])", "Unbounded")
    );
    assert!(filtered(&d));
    same_rows(&mut tx, "(a, b) > (1, 2)");
    // Of more: the key of the row's columns, and it leaves. (Beside `t_a` the rank takes
    // the narrower: a row bound is a bound, whether it leaves or not.)
    exec(&mut tx, "DROP INDEX t_a");
    exec(&mut tx, "CREATE INDEX t_abc ON t (a, b, c)");
    let d = debug(&tx, "(a, b) > (1, 2)");
    assert_eq!(
        access(&d),
        one("t_abc", "Excluded([Integer(1), Integer(2)])", "Unbounded")
    );
    assert!(!filtered(&d));
    same_rows(&mut tx, "(a, b) > (1, 2)");
    // Three columns, all in the index.
    let d = debug(&tx, "(a, b, c) >= (1, 2, 4)");
    assert_eq!(
        access(&d),
        one(
            "t_abc",
            "Included([Integer(1), Integer(2), Integer(4)])",
            "Unbounded"
        )
    );
    same_rows(&mut tx, "(a, b, c) >= (1, 2, 4)");
    // Columns out of the index's order: `(b, a)` reads no index on `(a, ...)`, and `(a,
    // c)` takes `a` alone of `(a, b, c)`.
    exec(&mut tx, "DROP INDEX t_abc");
    exec(&mut tx, "CREATE INDEX t_ab ON t (a, b)");
    assert_eq!(access(&debug(&tx, "(b, a) > (2, 1)")), "Scan");
    same_rows(&mut tx, "(b, a) > (2, 1)");
    let d = debug(&tx, "(a, c) > (1, 3)");
    assert_eq!(
        access(&d),
        one("t_ab", "Included([Integer(1)])", "Unbounded")
    );
    assert!(filtered(&d));
    same_rows(&mut tx, "(a, c) > (1, 3)");
    // After points: one range inside the point's entries.
    exec(&mut tx, "CREATE INDEX t_cab ON t (c, a, b)");
    let d = debug(&tx, "c = 3 AND (a, b) > (0, 9)");
    assert_eq!(
        access(&d),
        one(
            "t_cab",
            "Excluded([Integer(3), Integer(0), Integer(9)])",
            "Included([Integer(3)])"
        )
    );
    assert!(!filtered(&d));
    same_rows(&mut tx, "c = 3 AND (a, b) > (0, 9)");
}

#[test]
fn keyset_paging_reads_in_the_index_order() {
    let (_c, _magoi, db) = setup_tables("sql_row_picking_paging");
    let mut tx = db.begin().unwrap();
    for table in ["t", "u"] {
        exec(
            &mut tx,
            &format!("CREATE TABLE {table} (id INTEGER PRIMARY KEY, placed INTEGER, v INTEGER)"),
        );
    }
    exec(&mut tx, "CREATE INDEX t_placed_id ON t (placed, id)");
    let rows: Vec<String> = (1..=95)
        .map(|id| format!("({id}, {}, {})", (id * 37) % 23, id * 10))
        .collect();
    for table in ["t", "u"] {
        exec(
            &mut tx,
            &format!("INSERT INTO {table} VALUES {}", rows.join(", ")),
        );
    }
    // The plan: one range from the key, excluded, in the index's order, no filter.
    let text = "SELECT id, placed FROM t WHERE (placed, id) > (?, ?) ORDER BY placed, id LIMIT 10";
    let params = Params::positional([Value::Integer(5), Value::Integer(40)]);
    let debug = plan_with(&tx, text, &params);
    assert_eq!(
        access(&debug),
        "Index { index: \"t_placed_id\", ranges: [Range { from: Excluded([Integer(5), \
         Integer(40)]), to: Unbounded }], ids: InIndexOrder }"
    );
    assert!(!filtered(&debug), "{debug}");
    // Read at the factor 0, so that the read in the index's order is not given up: ten
    // rows by id, none walked.
    let prepared = sql::prepare(text).unwrap();
    let plan = sql::create_plan(&tx, &prepared, &params).unwrap();
    note::take();
    let result = run_with(&mut tx, plan, 0).unwrap();
    assert_eq!(result.len(), 10);
    assert_eq!(note::take(), (10, 0));
    // Page after page, against the table sorted.
    let all = query(&mut tx, "SELECT id, placed FROM u ORDER BY placed, id");
    let mut pages = Vec::new();
    let mut last: Option<(Value, Value)> = None;
    loop {
        let page = match &last {
            None => query(
                &mut tx,
                "SELECT id, placed FROM t ORDER BY placed, id LIMIT 10",
            ),
            Some((placed, id)) => query_with(
                &mut tx,
                text,
                &Params::positional([placed.clone(), id.clone()]),
            ),
        };
        if page.is_empty() {
            break;
        }
        let end = page.last().unwrap();
        last = Some((end[1].clone(), end[0].clone()));
        pages.extend(page);
    }
    assert_eq!(pages, all);
    // Backward: `<` and `DESC`, in the index's order reversed, the conjunct in the filter.
    let back = "SELECT id, placed FROM t WHERE (placed, id) < (?, ?) \
                ORDER BY placed DESC, id DESC LIMIT 10";
    let debug = plan_with(&tx, back, &params);
    assert!(access(&debug).ends_with("ids: InReverseOrder }"), "{debug}");
    assert!(filtered(&debug), "{debug}");
    let mut pages = Vec::new();
    let mut last = (Value::Integer(i64::MAX), Value::Integer(i64::MAX));
    loop {
        let page = query_with(
            &mut tx,
            back,
            &Params::positional([last.0.clone(), last.1.clone()]),
        );
        if page.is_empty() {
            break;
        }
        let end = page.last().unwrap();
        last = (end[1].clone(), end[0].clone());
        pages.extend(page);
    }
    let mut reversed = all.clone();
    reversed.reverse();
    assert_eq!(pages, reversed);
}

#[test]
fn under_a_write_and_in_a_join() {
    let (_c, _magoi, db) = setup_tables("sql_row_picking_writes");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // A write's `WHERE` picks it as a query's does.
    let debug = plan_with(
        &tx,
        "UPDATE t SET c = 0 WHERE (a, b) > (3, 1)",
        &Params::new(),
    );
    assert!(
        debug.contains(
            "access: Index { index: \"t_ab\", ranges: [Range { from: \
                        Excluded([Integer(3), Integer(1)]), to: Unbounded }]"
        ),
        "{debug}"
    );
    let debug = plan_with(&tx, "DELETE FROM t WHERE (a, b) <= (0, 2)", &Params::new());
    assert!(
        debug.contains("to: Included([Integer(0), Integer(2)])"),
        "{debug}"
    );
    for table in ["t", "u"] {
        let n = run(
            &mut tx,
            &format!("UPDATE {table} SET c = 0 WHERE (a, b) > (3, 1)"),
        )
        .unwrap()
        .rows_changed();
        assert_eq!(n, 9, "{table}");
        let n = run(
            &mut tx,
            &format!("DELETE FROM {table} WHERE (a, b) <= (0, 2)"),
        )
        .unwrap()
        .rows_changed();
        assert_eq!(n, 3, "{table}");
    }
    same_rows(&mut tx, "c = 0");
    same_rows(&mut tx, "TRUE");
    // At a join's first table, and held: the same rows by every order and read.
    let text = "SELECT t.id, u.id FROM t JOIN u ON u.id = t.id + 1 WHERE (t.a, t.b) > (3, 2)";
    let want = sorted(rows_with(&mut tx, text, &given(&[0, 1], Reads::Held), 0, u64::MAX).unwrap());
    assert!(!want.is_empty());
    for order in [[0, 1], [1, 0]] {
        for reads in [Reads::Held, Reads::Lookups, Reads::Chosen] {
            let got = rows_with(&mut tx, text, &given(&order, reads), 16, u64::MAX).unwrap();
            assert_eq!(sorted(got), want, "{order:?} {reads:?}");
        }
    }
    let first = super::support::plan_with(&tx, text, &given(&[0, 1], Reads::Chosen));
    let first = format!("{first:?}");
    assert!(
        first.contains("Excluded([Integer(3), Integer(2)])"),
        "{first}"
    );
    let held = super::support::plan_with(&tx, text, &given(&[1, 0], Reads::Chosen));
    let held = format!("{held:?}");
    assert!(
        held.contains("Excluded([Integer(3), Integer(2)])"),
        "{held}"
    );
}

// Row points and row sets (`docs/sql-row-values-plan.md`, section 7).

/// The ranges of a plan's index access, each `from..to` in short.
fn ranges(debug: &str) -> Vec<String> {
    let access = access(debug);
    access
        .split("Range { from: ")
        .skip(1)
        .map(|r| {
            let r = &r[..r.find(" }").unwrap()];
            r.replace(", to: ", "..")
        })
        .collect()
}

#[test]
fn row_points_as_ranges() {
    let (_c, _magoi, db) = setup_tables("sql_row_picking_points");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let point = |a: i64, b: i64| {
        let key = format!("[Integer({a}), Integer({b})]");
        format!("Included({key})..Included({key})")
    };
    // One range for each row of the list, in the index's order, each once: two, not four.
    for (conjunct, want) in [
        ("(a, b) IN ((3, 4), (1, 2))", vec![point(1, 2), point(3, 4)]),
        ("(b, a) IN ((4, 3), (2, 1))", vec![point(1, 2), point(3, 4)]),
        (
            "(a, b) IN ((1, 2), (1, 2), (3, 4))",
            vec![point(1, 2), point(3, 4)],
        ),
        // A row that holds a NULL, or a constant that is no value of its column's type,
        // equals no row: left out.
        ("(a, b) IN ((1, 2), (3, NULL))", vec![point(1, 2)]),
        ("(a, b) IN ((1, 2.5), (3, 4.0))", vec![point(3, 4)]),
        ("(a, b) IN ((NULL, 2))", vec![]),
        (
            "(a, b) IN ((1, 2)) AND (a, b) IN ((3, 4))",
            vec![point(1, 2)],
        ),
    ] {
        let debug = plan_with(
            &tx,
            &format!("SELECT * FROM t WHERE {conjunct}"),
            &Params::new(),
        );
        assert_eq!(ranges(&debug), want, "{conjunct}: {debug}");
        assert!(access(&debug).contains("t_ab"), "{debug}");
        same_rows(&mut tx, conjunct);
    }
    // Taken whole, it leaves the filter; the second of two on one column stays.
    let debug = plan_with(
        &tx,
        "SELECT * FROM t WHERE (a, b) IN ((1, 2), (3, 4))",
        &Params::new(),
    );
    assert!(!filtered(&debug), "{debug}");
    let debug = plan_with(
        &tx,
        "SELECT * FROM t WHERE (a, b) IN ((1, 2)) AND (a, b) IN ((3, 4))",
        &Params::new(),
    );
    assert!(filtered(&debug), "{debug}");
    // Not taken whole: on `(a, b)` a row of `(a, c)` gives points on `a` alone, and stays.
    let conjunct = "(a, c) IN ((1, 7), (3, 9), (1, 8))";
    let debug = plan_with(
        &tx,
        &format!("SELECT * FROM t WHERE {conjunct}"),
        &Params::new(),
    );
    assert_eq!(
        ranges(&debug),
        [
            "Included([Integer(1)])..Included([Integer(1)])",
            "Included([Integer(3)])..Included([Integer(3)])"
        ]
    );
    assert!(filtered(&debug), "{debug}");
    same_rows(&mut tx, conjunct);
    // Negated, of a column twice, or of a value that is no constant: not usable.
    for conjunct in [
        "(a, b) NOT IN ((1, 2))",
        "(a, a) IN ((1, 1))",
        "(a, b) IN ((1, c))",
    ] {
        let debug = plan_with(
            &tx,
            &format!("SELECT * FROM t WHERE {conjunct}"),
            &Params::new(),
        );
        assert_eq!(access(&debug), "Scan", "{conjunct}");
        same_rows(&mut tx, conjunct);
    }
    // The 64 counts its rows: 64 taken, 65 not.
    let list = |n: i64| -> String {
        let rows: Vec<String> = (0..n).map(|i| format!("({}, {})", i % 5, i)).collect();
        format!("(a, b) IN ({})", rows.join(", "))
    };
    let debug = plan_with(
        &tx,
        &format!("SELECT * FROM t WHERE {}", list(64)),
        &Params::new(),
    );
    assert_eq!(ranges(&debug).len(), 64);
    let debug = plan_with(
        &tx,
        &format!("SELECT * FROM t WHERE {}", list(65)),
        &Params::new(),
    );
    assert_eq!(access(&debug), "Scan");
    same_rows(&mut tx, &list(65));
}

#[test]
fn row_points_after_points_in_the_rank_and_holding_the_order() {
    let (_c, _magoi, db) = setup_tables("sql_row_picking_points_rank");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // After points: each point of `c` with each row.
    exec(&mut tx, "CREATE INDEX t_cab ON t (c, a, b)");
    let conjunct = "c IN (8, 9) AND (a, b) IN ((1, 2), (3, 4))";
    let debug = plan_with(
        &tx,
        &format!("SELECT * FROM t WHERE {conjunct}"),
        &Params::new(),
    );
    assert!(access(&debug).contains("t_cab"), "{debug}");
    assert_eq!(ranges(&debug).len(), 4);
    assert!(!filtered(&debug));
    same_rows(&mut tx, conjunct);
    // A unique index with points on every column is taken first.
    exec(&mut tx, "CREATE UNIQUE INDEX t_ba ON t (b, a)");
    let debug = plan_with(
        &tx,
        "SELECT * FROM t WHERE (a, b) IN ((1, 2), (3, 4)) AND c > 0",
        &Params::new(),
    );
    assert!(access(&debug).contains("t_ba"), "{debug}");
    assert_eq!(
        ranges(&debug),
        [
            "Included([Integer(2), Integer(1)])..Included([Integer(2), Integer(1)])",
            "Included([Integer(4), Integer(3)])..Included([Integer(4), Integer(3)])"
        ]
    );
    exec(&mut tx, "DROP INDEX t_ba");
    exec(&mut tx, "DROP INDEX t_cab");
    // A list of one row holds its columns to one point: an `ORDER BY` of the next column
    // is held by the index.
    exec(&mut tx, "DROP INDEX t_ab");
    exec(&mut tx, "CREATE INDEX t_abc ON t (a, b, c)");
    let text = "SELECT id FROM t WHERE (a, b) IN ((1, 2)) ORDER BY c LIMIT 2";
    let debug = plan_with(&tx, text, &Params::new());
    assert!(access(&debug).ends_with("ids: InIndexOrder }"), "{debug}");
    let text = "SELECT id FROM t WHERE (a, b) IN ((1, 2), (1, 3)) ORDER BY c LIMIT 2";
    let debug = plan_with(&tx, text, &Params::new());
    assert!(access(&debug).ends_with("ids: Sorted }"), "{debug}");
}

/// `w (id, a, b, c)` with an index on `(a, b)` and its twin `z` with none, 200 rows;
/// `v (x, y)`, the rows the subqueries read.
fn setup_sets(tx: &mut Tx<Sim>) {
    for text in [
        "CREATE TABLE w (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, c INTEGER)",
        "CREATE INDEX w_ab ON w (a, b)",
        "CREATE TABLE z (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, c INTEGER)",
        "CREATE TABLE v (id INTEGER PRIMARY KEY, x INTEGER, y INTEGER)",
        "INSERT INTO v VALUES (1, 2, 3), (2, 4, 1), (3, 2, NULL), (4, 2, 3)",
    ] {
        exec(tx, text);
    }
    let rows: Vec<String> = (1..=200)
        .map(|i| format!("({i}, {}, {}, {})", i % 10, i % 7, i % 3))
        .collect();
    for table in ["w", "z"] {
        exec(
            tx,
            &format!("INSERT INTO {table} VALUES {}", rows.join(", ")),
        );
    }
}

/// `text` on `w` gives the rows the same statement gives on `z`, at both factors.
#[track_caller]
fn same_as_the_twin(tx: &mut Tx<Sim>, text: &str) {
    let twin = text.replace(" FROM w", " FROM z");
    let want = sorted(query(tx, &twin));
    for factor in [0, u64::MAX] {
        let prepared = sql::prepare(text).unwrap();
        let plan = sql::create_plan(tx, &prepared, &Params::new()).unwrap();
        let got = run_with(tx, plan, factor).unwrap().rows().to_vec();
        assert_eq!(sorted(got), want, "{text} at {factor}");
    }
}

#[test]
fn a_row_set_is_a_made_read() {
    let (_c, _magoi, db) = setup_tables("sql_row_picking_sets");
    let mut tx = db.begin().unwrap();
    setup_sets(&mut tx);
    // A made read, its conjunct kept in the filter.
    let text = "SELECT id FROM w WHERE (a, b) IN (SELECT x, y FROM v WHERE id = 1)";
    let debug = plan_with(&tx, text, &Params::new());
    assert!(
        access(&debug)
            .starts_with("Made { index: \"w_ab\", values: [Template { column: 1, form: RowSet {"),
        "{debug}"
    );
    assert!(debug.contains("filter: Some(Row(InSubquery"), "{debug}");
    same_as_the_twin(&mut tx, text);
    // The rule of the set: one row, one range, read where its search, 11 and 4 probes of 9,
    // 47, is below 200; each row of
    // it read by its id, and the subquery's one row of `v` by its id too.
    let reads = |tx: &mut Tx<Sim>, text: &str| {
        let prepared = sql::prepare(text).unwrap();
        let plan = sql::create_plan(tx, &prepared, &Params::new()).unwrap();
        note::take();
        let rows = run_with(tx, plan, 0).unwrap().rows().to_vec();
        (note::take(), rows.len() as u64)
    };
    let one = (1..=200).filter(|i| i % 10 == 2 && i % 7 == 3).count() as u64;
    assert_eq!(reads(&mut tx, text), ((one + 1, 0), one));
    // Four complete rows, 188, are read by their ids; five, 235, are not below 200, and the
    // table is scanned; the partial row (2, NULL) is no point and does not count.
    exec(
        &mut tx,
        "INSERT INTO v VALUES (5, 1, 1), (6, 3, 3), (7, 5, 5)",
    );
    let kept = |points: &[(i32, i32)]| {
        (1..=200)
            .filter(|i| points.contains(&(i % 10, i % 7)))
            .count() as u64
    };
    let points = [(2, 3), (4, 1), (1, 1), (3, 3), (5, 5)];
    let text = "SELECT id FROM w WHERE (a, b) IN (SELECT x, y FROM v WHERE x + 0 < 5)";
    let four = kept(&points[..4]);
    assert_eq!(reads(&mut tx, text), ((four, 7), four));
    same_as_the_twin(&mut tx, text);
    let text = "SELECT id FROM w WHERE (a, b) IN (SELECT x, y FROM v)";
    assert_eq!(reads(&mut tx, text), ((0, 7 + 200), kept(&points)));
    same_as_the_twin(&mut tx, text);
    let text = "SELECT id FROM w WHERE (a, b) IN (SELECT x, y FROM v WHERE id IN (3, 4))";
    let ((by_id, walked), _) = reads(&mut tx, text);
    assert_eq!((by_id, walked), (one + 2, 0), "the partial row is no point");
    same_as_the_twin(&mut tx, text);
    // Not even where an entry holds the partial row's values: (2, NULL) reads no row.
    for table in ["w", "z"] {
        exec(
            &mut tx,
            &format!("INSERT INTO {table} VALUES (201, 2, NULL, 0)"),
        );
    }
    let ((by_id, walked), _) = reads(&mut tx, text);
    assert_eq!((by_id, walked), (one + 2, 0), "the partial row is no point");
    same_as_the_twin(&mut tx, text);
    for table in ["w", "z"] {
        exec(&mut tx, &format!("DELETE FROM {table} WHERE id = 201"));
    }
    // `= ANY` is the `IN`; `NOT IN`, a correlated one, `<> ALL` and the others are not
    // usable.
    let text = "SELECT id FROM w WHERE (a, b) = ANY (SELECT x, y FROM v WHERE id = 1)";
    assert!(access(&plan_with(&tx, text, &Params::new())).starts_with("Made"));
    same_as_the_twin(&mut tx, text);
    for text in [
        "SELECT id FROM w WHERE (a, b) NOT IN (SELECT x, y FROM v WHERE id = 1)",
        "SELECT id FROM w AS m WHERE (a, b) IN (SELECT x, y FROM v WHERE v.id = m.c)",
        "SELECT id FROM w WHERE (a, b) <> ALL (SELECT x, y FROM v WHERE id = 1)",
        "SELECT id FROM w WHERE (a, b) > ANY (SELECT x, y FROM v WHERE id = 1)",
    ] {
        assert_eq!(
            access(&plan_with(&tx, text, &Params::new())),
            "Scan",
            "{text}"
        );
        same_as_the_twin(&mut tx, text);
    }
    // On `(b, a)`: the set's rows in the index's order.
    exec(&mut tx, "DROP INDEX w_ab");
    exec(&mut tx, "CREATE INDEX w_ba ON w (b, a)");
    let text = "SELECT id FROM w WHERE (a, b) IN (SELECT x, y FROM v WHERE id = 1)";
    assert!(access(&plan_with(&tx, text, &Params::new())).starts_with("Made { index: \"w_ba\""));
    assert_eq!(reads(&mut tx, text), ((one + 1, 0), one));
    same_as_the_twin(&mut tx, text);
}

#[test]
fn a_row_set_under_a_tail_a_grouping_a_write_and_a_join() {
    let (_c, _magoi, db) = setup_tables("sql_row_picking_sets_tail");
    let mut tx = db.begin().unwrap();
    setup_sets(&mut tx);
    // Never in the index's order: sorted.
    for text in [
        "SELECT id FROM w WHERE (a, b) IN (SELECT x, y FROM v WHERE id = 1) ORDER BY a, b, id LIMIT 3",
        "SELECT id FROM w WHERE (a, b) IN (SELECT x, y FROM v WHERE id = 1) LIMIT 2",
        "SELECT c, count(*) FROM w WHERE (a, b) IN (SELECT x, y FROM v WHERE id = 1) GROUP BY c",
    ] {
        let debug = plan_with(&tx, text, &Params::new());
        assert!(debug.contains("ids: Sorted"), "{text}: {debug}");
        same_as_the_twin(&mut tx, text);
    }
    // At a join's first table and a held one: the same rows by every order and read.
    let text = "SELECT w.id, v.id FROM w JOIN v ON v.id = w.c \
                WHERE (w.a, w.b) IN (SELECT x, y FROM v WHERE id = 1)";
    let want = sorted(rows_with(&mut tx, text, &given(&[0, 1], Reads::Held), 0, u64::MAX).unwrap());
    assert!(!want.is_empty());
    for order in [[0, 1], [1, 0]] {
        for reads in [Reads::Held, Reads::Lookups, Reads::Chosen] {
            for factor in [0, 16, u64::MAX] {
                let got =
                    rows_with(&mut tx, text, &given(&order, reads), factor, u64::MAX).unwrap();
                assert_eq!(sorted(got), want, "{order:?} {reads:?} {factor}");
            }
        }
    }
    // Row points at a join's tables: the same.
    let text = "SELECT w.id, v.id FROM w JOIN v ON v.id = w.c WHERE (w.a, w.b) IN ((2, 3), (4, 1))";
    let want = sorted(rows_with(&mut tx, text, &given(&[0, 1], Reads::Held), 0, u64::MAX).unwrap());
    for order in [[0, 1], [1, 0]] {
        for reads in [Reads::Held, Reads::Lookups, Reads::Chosen] {
            let got = rows_with(&mut tx, text, &given(&order, reads), 0, u64::MAX).unwrap();
            assert_eq!(sorted(got), want, "{order:?} {reads:?}");
        }
    }
    // A write's `WHERE`.
    let text = "UPDATE w SET c = 9 WHERE (a, b) IN (SELECT x, y FROM v WHERE id = 1)";
    assert!(plan_with(&tx, text, &Params::new()).contains("access: Made { index: \"w_ab\""));
    let n = run(&mut tx, text).unwrap().rows_changed();
    let m = run(&mut tx, &text.replace("UPDATE w", "UPDATE z"))
        .unwrap()
        .rows_changed();
    assert_eq!(n, m);
    same_as_the_twin(&mut tx, "SELECT id, c FROM w");
    let text = "DELETE FROM w WHERE (a, b) IN (SELECT x, y FROM v WHERE id = 2)";
    assert!(plan_with(&tx, text, &Params::new()).contains("access: Made { index: \"w_ab\""));
    let n = run(&mut tx, text).unwrap().rows_changed();
    let m = run(&mut tx, &text.replace("FROM w", "FROM z"))
        .unwrap()
        .rows_changed();
    assert_eq!(n, m);
    same_as_the_twin(&mut tx, "SELECT id FROM w");
}

/// A made read answers a row bound only where the index takes its whole key: on `(a,
/// b)`, `(b, c) > (1, 1)` after a value known when the read opens is the bound of `[1]`,
/// included, and stays in the filter; on `(a, b, c)` it leaves.
#[test]
fn a_made_read_keeps_a_row_bound_the_index_cuts() {
    let (_c, _magoi, db) = setup_tables("sql_row_picking_made_bound");
    let mut tx = db.begin().unwrap();
    setup_sets(&mut tx);
    let text = "SELECT id FROM w WHERE a = (SELECT max(x) FROM v) AND (b, c) > (1, 1)";
    let debug = plan_with(&tx, text, &Params::new());
    assert!(
        access(&debug).starts_with("Made { index: \"w_ab\""),
        "{debug}"
    );
    assert!(debug.contains("filter: Some(Row(Compare"), "{debug}");
    same_as_the_twin(&mut tx, text);
    // A row `BETWEEN` the same, a made read's range of both bounds kept in the filter.
    let between =
        "SELECT id FROM w WHERE a = (SELECT max(x) FROM v) AND (b, c) BETWEEN (1, 1) AND (5, 0)";
    let debug = plan_with(&tx, between, &Params::new());
    assert!(
        access(&debug).starts_with("Made { index: \"w_ab\""),
        "{debug}"
    );
    assert!(debug.contains("filter: Some(Row(Between"), "{debug}");
    same_as_the_twin(&mut tx, between);
    // A join's lookup on `w_ab` the same: `w.a` from the outer row, and the row bound, its
    // key cut to `b`, kept beside it (the row (2, 1, 1), id 22, is the one it would let in).
    let join = "SELECT v.id, w.id FROM v JOIN w ON w.a = v.x AND (w.b, w.c) > (1, 1)";
    let want = sorted(rows_with(&mut tx, join, &given(&[0, 1], Reads::Held), 0, u64::MAX).unwrap());
    assert!(!want.is_empty());
    assert!(!want.iter().any(|r| r[1] == Value::Integer(22)));
    for reads in [Reads::Lookups, Reads::Chosen] {
        for factor in [0, u64::MAX] {
            let got = rows_with(&mut tx, join, &given(&[0, 1], reads), factor, u64::MAX).unwrap();
            assert_eq!(sorted(got), want, "{reads:?} {factor}");
        }
    }
    exec(&mut tx, "DROP INDEX w_ab");
    exec(&mut tx, "CREATE INDEX w_abc ON w (a, b, c)");
    let debug = plan_with(&tx, text, &Params::new());
    assert!(
        access(&debug).starts_with("Made { index: \"w_abc\""),
        "{debug}"
    );
    assert!(debug.contains("filter: None"), "{debug}");
    same_as_the_twin(&mut tx, text);
}
