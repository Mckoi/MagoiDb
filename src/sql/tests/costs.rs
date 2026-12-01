//! The counts plan's measurement, part two (`docs/sql-counts-plan.md`, section 9), the
//! statistics plan's, part three (`docs/sql-statistics-plan.md`, section 9), and the
//! subquery-joins plan's, part four (`docs/sql-subquery-joins-plan.md`, section 20), and the
//! heuristics plan's, part five (`docs/sql-heuristics-plan.md`, section 10), and part six, and
//! the ordered-reads plan's, part seven (`docs/sql-ordered-reads-plan.md`, section 18), at
//! the end. Part two: each
//! statement whose plan the plan chooses, planned and run as chosen and with each other
//! choice forced, on a `Magoi::local` system of the single shape, each timed from the plan
//! to the last row, so that a count's own cost is in the time. Ignored, and run by hand on
//! the laptop server in a release build:
//!
//! ```text
//! SQL_COSTS_DIR=<dir> cargo test --release -p db sql_costs_part_two -- --ignored --nocapture
//! ```
//!
//! `SQL_COSTS_ROWS` gives the sizes (default `100000,1000000`). Section 9 left open whether
//! part two is a scenario of the load tool or a test that prints: a choice is forced through
//! `Choices`, which only the crate's tests can give (`sql::create_plan_with`), so it is a
//! test that prints, as the joins plan's step 8 was measured.

use std::ops::Bound;
use std::time::{Duration, Instant};

use crate::magoi::{LocalConfig, LocalConnector, Magoi, TreeCaps};
use crate::model::tables::{self, Column, Db, Index, TableDef, Type, Value};
use crate::sql::exec::{self, HOLD_BYTES, WALK_FACTOR};
use crate::sql::plan::estimate::SETS_OF_TEN;
use crate::sql::plan::{Choices, Counts, InOrder, LoopOrder, Pick, Reads, Tuning};
use crate::sql::{self, Params};

/// The rounds each statement is run in.
const ROUNDS: usize = 3;

/// A column of INTEGERs.
fn int(name: &str) -> Column {
    Column::new(name, Type::Integer).not_null()
}

/// The tables, `n` rows the long ones: `c` (`p` of 10 values spread, `q` of 1,000, `w` the
/// id, `z` 1 in the last tenth of the ids and 0 before), an index on each; `e` (a tenth as
/// long, `k` every tenth id of `c`) and `f` (a tenth as long, `x` every thirtieth), an index
/// on each; `h` (`v` the id, `g` of 100 values), an index on `v` and one on `g`; and `s999`
/// and `s1000`, of 999 and 1,000 rows, as `c`'s `p` and `q`.
fn load(db: &Db<LocalConnector>, n: u64) {
    let mut tx = db.begin().unwrap();
    let c = [int("id"), int("p"), int("q"), int("w"), int("z")];
    let ci = [
        Index::primary("c_pkey", &["id"]),
        Index::new("c_p", &["p"]),
        Index::new("c_q", &["q"]),
        Index::new("c_w", &["w"]),
        Index::new("c_z", &["z"]),
    ];
    let tenth = n - n / 10;
    let rows = (1..=n).map(|i| {
        [i, i % 10, i % 1_000, i, u64::from(i > tenth)]
            .map(|v| Value::Integer(v as i64))
            .to_vec()
    });
    let def = TableDef {
        name: "c",
        columns: &c,
        indexes: &ci,
    };
    tx.load_table(&def, rows).unwrap();
    for (name, step, index) in [("e", 10, "e_k"), ("f", 30, "f_x")] {
        let columns = [int("id"), int("k")];
        let indexes = [
            Index::primary(format!("{name}_pkey"), &["id"]),
            Index::new(index, &["k"]),
        ];
        let rows =
            (1..=n / 10).map(|i| vec![Value::Integer(i as i64), Value::Integer((i * step) as i64)]);
        let def = TableDef {
            name,
            columns: &columns,
            indexes: &indexes,
        };
        tx.load_table(&def, rows).unwrap();
    }
    let h = [int("id"), int("v"), int("g")];
    let hi = [
        Index::primary("h_pkey", &["id"]),
        Index::new("h_v", &["v"]),
        Index::new("h_g", &["g"]),
    ];
    let rows = (1..=n).map(|i| [i, i, i % 100].map(|v| Value::Integer(v as i64)).to_vec());
    let def = TableDef {
        name: "h",
        columns: &h,
        indexes: &hi,
    };
    tx.load_table(&def, rows).unwrap();
    for (name, m) in [("s999", 999u64), ("s1000", 1_000)] {
        let columns = [int("id"), int("p"), int("q")];
        let indexes = [
            Index::primary(format!("{name}_pkey"), &["id"]),
            Index::new(format!("{name}_p"), &["p"]),
            Index::new(format!("{name}_q"), &["q"]),
        ];
        let rows = (1..=m).map(|i| {
            [i, i % 10, i % 1_000]
                .map(|v| Value::Integer(v as i64))
                .to_vec()
        });
        let def = TableDef {
            name,
            columns: &columns,
            indexes: &indexes,
        };
        tx.load_table(&def, rows).unwrap();
    }
    // `e2`, a thousandth as long, `k` the thousandth ids of `c` past 7, every one in `h`'s
    // `g = 7`.
    let columns = [int("id"), int("k")];
    let indexes = [
        Index::primary("e2_pkey", &["id"]),
        Index::new("e2_k", &["k"]),
    ];
    let rows = (1..=n / 1_000).map(|i| {
        vec![
            Value::Integer(i as i64),
            Value::Integer((i * 1_000 + 7) as i64),
        ]
    });
    let def = TableDef {
        name: "e2",
        columns: &columns,
        indexes: &indexes,
    };
    tx.load_table(&def, rows).unwrap();
    // Around `COUNTED_ROWS`: `ta<m>`, `p` and `q` as `c`'s, an index on each, whose counts
    // are a search of one INTEGER column; and `tb<m>`, `p`, `q` and `s` (twelve letters),
    // an index on `p`, one on `s` (TEXT, no prefix, as `CREATE INDEX` makes it) and one on
    // `(p, q)`, whose first column repeats: the counts part one found dear.
    for m in SMALL {
        let columns = [int("id"), int("p"), int("q")];
        let indexes = [
            Index::primary(format!("ta{m}_pkey"), &["id"]),
            Index::new(format!("ta{m}_p"), &["p"]),
            Index::new(format!("ta{m}_q"), &["q"]),
        ];
        let rows = (1..=m).map(|i| {
            [i, i % 10, i % 1_000]
                .map(|v| Value::Integer(v as i64))
                .to_vec()
        });
        let name = format!("ta{m}");
        let def = TableDef {
            name: &name,
            columns: &columns,
            indexes: &indexes,
        };
        tx.load_table(&def, rows).unwrap();
        let columns = [
            int("id"),
            int("p"),
            int("q"),
            Column::new("s", Type::Text).not_null(),
        ];
        let indexes = [
            Index::primary(format!("tb{m}_pkey"), &["id"]),
            Index::new(format!("tb{m}_p"), &["p"]),
            Index::new(format!("tb{m}_s"), &["s"]),
            Index::new(format!("tb{m}_pq"), &["p", "q"]),
        ];
        let rows = (1..=m).map(|i| {
            let ints = [i, i % 10, i % 1_000].map(|v| Value::Integer(v as i64));
            let mut row = ints.to_vec();
            row.push(Value::text(letters(i)));
            row
        });
        let name = format!("tb{m}");
        let def = TableDef {
            name: &name,
            columns: &columns,
            indexes: &indexes,
        };
        tx.load_table(&def, rows).unwrap();
    }
    tx.commit().unwrap();
}

/// The sizes of `ta` and `tb`, around `COUNTED_ROWS`.
const SMALL: [u64; 4] = [100, 300, 1_000, 3_000];

/// Twelve letters of `i`, distinct enough.
fn letters(i: u64) -> String {
    let mut z = i.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0x5555_5555;
    (0..12)
        .map(|_| {
            z = z.rotate_left(5).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            (b'a' + (z % 26) as u8) as char
        })
        .collect()
}

/// One way of planning a statement: its name and its choices, and whether every set is
/// weighed as ten values.
struct Way {
    name: String,
    choices: Choices,
    ten: bool,
}

impl Way {
    fn new(name: &str, choices: Choices) -> Self {
        Way {
            name: name.to_string(),
            choices,
            ten: false,
        }
    }
}

/// The read of a plan, its `EXPLAIN` lines that name a read, on one line.
fn reads_of(plan: &sql::Plan) -> String {
    (plan.to_string().lines())
        .map(str::trim)
        .filter(|l| {
            ["scan ", "search ", "hold ", "lookup ", "index ", "ids: "]
                .iter()
                .any(|w| l.starts_with(w))
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// `text` planned by `way` and run in a transaction of its own of `db`, begun untimed, so
/// that no count finds the rows another run's searches read (as part one found, a warm
/// transaction understates a count): timed from the plan to its last row, the time, the
/// rows it gave, and its reads.
fn once(db: &Db<LocalConnector>, text: &str, way: &Way) -> (Duration, usize, String) {
    let mut tx = db.begin().unwrap();
    SETS_OF_TEN.with(|t| t.set(way.ten));
    let prepared = sql::prepare(text).unwrap();
    let started = Instant::now();
    let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &way.choices)
        .unwrap_or_else(|e| panic!("{text}: {e:?}"));
    let reads = reads_of(&plan);
    let result =
        exec::run_with(&mut tx, plan, WALK_FACTOR).unwrap_or_else(|e| panic!("{text}: {e:?}"));
    let took = started.elapsed();
    SETS_OF_TEN.with(|t| t.set(false));
    (took, result.len(), reads)
}

/// The `estimate:` lines of `text`'s plan by `way`, the numbers the planner had.
fn numbers_of(db: &Db<LocalConnector>, text: &str, way: &Way) -> Vec<String> {
    let tx = db.begin().unwrap();
    SETS_OF_TEN.with(|t| t.set(way.ten));
    let prepared = sql::prepare(&format!("EXPLAIN ESTIMATE {text}")).unwrap();
    let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &way.choices).unwrap();
    SETS_OF_TEN.with(|t| t.set(false));
    (plan.to_string().lines())
        .map(str::trim)
        .filter(|l| l.starts_with("estimate:"))
        .map(str::to_string)
        .collect()
}

/// Runs `text` each way, `ROUNDS` rounds, and prints each way's reads, its least time, its
/// greatest, in rows walked of `unit` and over the fastest way's least; a way whose reads
/// another earlier one already made is run all the same, named beside it.
fn measure(db: &Db<LocalConnector>, label: &str, text: &str, ways: &[Way], unit: Duration) {
    println!();
    println!("-- {label}: {text}");
    let mut results: Vec<(String, Duration, Duration, usize, String)> = Vec::new();
    for way in ways {
        let mut times = Vec::new();
        let mut last = (0, String::new());
        for _ in 0..ROUNDS {
            let (took, rows, reads) = once(db, text, way);
            times.push(took);
            last = (rows, reads);
        }
        let least = *times.iter().min().unwrap();
        let most = *times.iter().max().unwrap();
        results.push((way.name.clone(), least, most, last.0, last.1));
    }
    let fastest = results.iter().map(|r| r.1).min().unwrap();
    for (name, least, most, rows, reads) in &results {
        let walked = |d: &Duration| d.as_secs_f64() / unit.as_secs_f64();
        println!(
            "   {name:<20} {:>10.0} - {:>10.0} rows walked  x{:<6.2} {rows:>8} rows  {reads}",
            walked(least),
            walked(most),
            least.as_secs_f64() / fastest.as_secs_f64(),
        );
    }
    println!("   numbers (chosen): {:?}", numbers_of(db, text, &ways[0]));
}

/// The ways of one table: as chosen, by the rule, and as each of its first four reads.
fn one_table() -> Vec<Way> {
    let mut ways = vec![
        Way::new("chosen", Choices::default()),
        Way::new(
            "rule",
            Choices {
                pick: Some(Pick::Rule),
                ..Choices::default()
            },
        ),
    ];
    for k in 0..4 {
        ways.push(Way::new(
            &format!("read {k}"),
            Choices {
                counts: Some(Counts::Never),
                pick: Some(Pick::Nth(k)),
                ..Choices::default()
            },
        ));
    }
    ways
}

/// The ways of one table with a way counted whatever the table's length.
fn one_table_counted() -> Vec<Way> {
    let mut ways = one_table();
    ways.insert(
        1,
        Way::new(
            "counted",
            Choices {
                counts: Some(Counts::Always),
                pick: Some(Pick::Chosen),
                ..Choices::default()
            },
        ),
    );
    ways
}

/// The ways of a join of two tables: as chosen, by the rule, and in each order with its
/// reads chosen and with lookups.
fn two_tables() -> Vec<Way> {
    let mut ways = vec![
        Way::new("chosen", Choices::default()),
        Way::new(
            "rule",
            Choices {
                counts: Some(Counts::Never),
                pick: Some(Pick::Rule),
                ..Choices::default()
            },
        ),
    ];
    for order in [[0, 1], [1, 0]] {
        for (reads, name) in [(Reads::Chosen, "chosen reads"), (Reads::Lookups, "lookups")] {
            ways.push(Way::new(
                &format!("{order:?} {name}"),
                Choices {
                    order: LoopOrder::Given(order.to_vec()),
                    reads,
                    counts: Some(Counts::Chosen),
                    pick: Some(Pick::Chosen),
                    ..Choices::default()
                },
            ));
        }
    }
    ways
}

#[test]
#[ignore = "a measurement, run by hand: docs/sql-counts-plan.md, section 9"]
fn sql_costs_part_two() {
    let sizes: Vec<u64> = std::env::var("SQL_COSTS_ROWS")
        .unwrap_or_else(|_| "100000,1000000".to_string())
        .split(',')
        .map(|s| s.trim().parse().unwrap())
        .collect();
    let root = std::env::var("SQL_COSTS_DIR").map_or_else(|_| std::env::temp_dir(), Into::into);
    for n in sizes {
        let dir = root.join(format!("sql-costs-two-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = LocalConfig {
            registry: crate::model::registry(),
            ..LocalConfig::single()
        };
        let magoi = Magoi::local(&dir, config).unwrap();
        magoi
            .create_partition("bench", tables::KIND, TreeCaps::DEFAULT)
            .unwrap();
        let partition = magoi.partition("bench").unwrap();
        let db = Db::new(&partition).unwrap();
        let started = Instant::now();
        load(&db, n);
        println!();
        println!("== {n} rows, loaded in {:?}", started.elapsed());
        let tx = db.begin().unwrap();
        let c = tx.table("c").unwrap().unwrap();
        // The unit: a row walked, the best of three walks of `c`.
        let unit = (0..3)
            .map(|_| {
                let started = Instant::now();
                let walked = tx.rows(&c, 0).unwrap().count();
                assert_eq!(walked as u64, n);
                started.elapsed() / n as u32
            })
            .min()
            .unwrap();
        println!("   a row walked: {unit:?}");
        let half = n / 2;
        // Two indexes of one table at several selectivities: `p` a tenth, `q` from a
        // thousandth to a half.
        for (label, text) in [
            (
                "1a, p 10% and q 0.1%",
                "SELECT id FROM c WHERE p = 3 AND q = 7".to_string(),
            ),
            (
                "1b, p 30% and q 1%",
                "SELECT id FROM c WHERE p IN (1, 2, 3) AND q < 10".to_string(),
            ),
            (
                "1c, p 30% and q 10%",
                "SELECT id FROM c WHERE p IN (1, 2, 3) AND q < 100".to_string(),
            ),
            (
                "1d, p 30% and q 50%",
                "SELECT id FROM c WHERE p IN (1, 2, 3) AND q < 500".to_string(),
            ),
        ] {
            measure(&db, label, &text, &one_table(), unit);
        }
        // The `WHERE`'s index against the order's: the kept rows spread evenly, all at the
        // far end, and at the near end of the order read backward.
        for (label, text) in [
            (
                "2a, spread",
                "SELECT id FROM c WHERE p = 3 ORDER BY w LIMIT 10",
            ),
            (
                "2b, at the far end",
                "SELECT id FROM c WHERE z = 1 ORDER BY w LIMIT 10",
            ),
            (
                "2c, at the near end",
                "SELECT id FROM c WHERE z = 1 ORDER BY w DESC LIMIT 10",
            ),
        ] {
            measure(&db, label, text, &one_table(), unit);
        }
        // A join whose first table's range is narrow and wide.
        for (label, text) in [
            (
                "3a, narrow",
                "SELECT count(*) FROM c JOIN e ON e.k = c.w WHERE c.w < 1000".to_string(),
            ),
            (
                "3b, wide",
                format!("SELECT count(*) FROM c JOIN e ON e.k = c.w WHERE c.w < {half}"),
            ),
        ] {
            measure(&db, label, &text, &two_tables(), unit);
        }
        // The same statements just under and just over `COUNTED_ROWS`.
        for table in ["s999", "s1000"] {
            let text = format!("SELECT id FROM {table} WHERE p = 3 AND q = 7");
            measure(&db, &format!("4, {table}"), &text, &one_table(), unit);
            let text = format!(
                "SELECT count(*) FROM {table} JOIN e ON e.id = {table}.id WHERE {table}.p = 3 \
                 AND {table}.q < 100"
            );
            measure(
                &db,
                &format!("4, {table} joined"),
                &text,
                &two_tables(),
                unit,
            );
        }
        // Around `COUNTED_ROWS`, every table counted and not: a count of one INTEGER column
        // where the rule picks the read of 10% over the one of 0.1%; and, on `tb`, the rule
        // picking `p`'s 10% over `s`'s one row, its counts of `s` and of `(p, q)` dear; and
        // a statement whose rule is right, whose counts are all cost.
        for m in SMALL {
            let text = format!("SELECT id FROM ta{m} WHERE p = 3 AND q = 7");
            measure(
                &db,
                &format!("4c, ta{m}"),
                &text,
                &one_table_counted(),
                unit,
            );
            let text = format!("SELECT id FROM tb{m} WHERE p = 3 AND s = '{}'", letters(13));
            measure(
                &db,
                &format!("4d, tb{m}, s"),
                &text,
                &one_table_counted(),
                unit,
            );
            let text = format!("SELECT id FROM tb{m} WHERE p = 3 AND q < 5 AND s > 'm'");
            measure(
                &db,
                &format!("4e, tb{m}, the rule right"),
                &text,
                &one_table_counted(),
                unit,
            );
        }
        // A set at the edge of its rule (`n * SEARCH < length`: 1,000 values a 100,000 rows),
        // sized by its subquery's estimate and by ten values.
        for (label, set) in [
            ("5a, below the edge", format!("g = 7 AND v < {half}")),
            ("5b, at the edge", "g = 7".to_string()),
            ("5c, above the edge", "g IN (7, 8)".to_string()),
        ] {
            let text = format!(
                "SELECT count(*) FROM c JOIN e ON e.k = c.w WHERE c.w IN (SELECT v FROM h \
                 WHERE {set})"
            );
            let mut ways = two_tables();
            let mut ten = Way::new("chosen, ten", Choices::default());
            ten.ten = true;
            ways.insert(1, ten);
            measure(&db, label, &text, &ways, unit);
        }
        // A set whose size the two rules weigh apart: sized by its estimate, `c`'s made read
        // costs more than `e2` first and `c` looked up; as ten values, less.
        let text = format!(
            "SELECT count(*) FROM c JOIN e2 ON e2.k = c.w WHERE c.w IN (SELECT v FROM h WHERE              g = 7 AND v < {half})"
        );
        let mut ways = two_tables();
        let mut ten = Way::new("chosen, ten", Choices::default());
        ten.ten = true;
        ways.insert(1, ten);
        measure(&db, "5d, a short table beside the set", &text, &ways, unit);
        // A correlated subquery in a join's conjunct, its table early and late in the loops.
        let text = "SELECT count(*) FROM c JOIN e ON e.k = c.w WHERE c.p = 3 AND EXISTS \
                    (SELECT 1 FROM f WHERE f.k = e.k)";
        measure(&db, "6, a correlated EXISTS", text, &two_tables(), unit);
        drop(tx);
        drop(db);
        drop(partition);
        drop(magoi);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ---------------------------------------------------------------------------------------
// The statistics plan's measurement (`docs/sql-statistics-plan.md`, section 9), part three
// of this file: run by hand on the laptop server as part two is,
//
//     SQL_COSTS_DIR=<dir> cargo test --release -p db sql_costs_part_three -- --ignored --nocapture
//
// `SQL_COSTS_ROWS` gives the sizes, as for part two.

/// The tables of part three, `n` the long ones' rows: `c` as part two's, its five indexes;
/// `orders` (`status` of 5 values, `user_id` of 3 orders a user, `skew` 0 in half the rows
/// and of 1,000 values in the rest), an index on each; `rates` (5 rows, `k` its key and `v`
/// the same, an index on it); `users` (`n / 3` rows, `g` of 100 values); `kinds` (10 rows, as
/// `rates`); and, of each of
/// `orders` and `users`, a tenth as long, `orders_t` and `users_t`, whose analysis stands
/// for the long tables' analysed at a tenth of their rows.
fn load_three(db: &Db<LocalConnector>, n: u64) {
    let mut tx = db.begin().unwrap();
    let c = [int("id"), int("p"), int("q"), int("w"), int("z")];
    let ci = [
        Index::primary("c_pkey", &["id"]),
        Index::new("c_p", &["p"]),
        Index::new("c_q", &["q"]),
        Index::new("c_w", &["w"]),
        Index::new("c_z", &["z"]),
    ];
    let tenth = n - n / 10;
    let rows = (1..=n).map(|i| {
        [i, i % 10, i % 1_000, i, u64::from(i > tenth)]
            .map(|v| Value::Integer(v as i64))
            .to_vec()
    });
    let def = TableDef {
        name: "c",
        columns: &c,
        indexes: &ci,
    };
    tx.load_table(&def, rows).unwrap();
    for (name, m) in [("orders", n), ("orders_t", n / 10)] {
        let columns = [int("id"), int("status"), int("user_id"), int("skew")];
        let indexes = [
            Index::primary(format!("{name}_pkey"), &["id"]),
            Index::new(format!("{name}_status"), &["status"]),
            Index::new(format!("{name}_user"), &["user_id"]),
            Index::new(format!("{name}_skew"), &["skew"]),
        ];
        let users = (m / 3).max(1);
        let rows = (1..=m).map(|i| {
            let skew = if i % 2 == 0 { 0 } else { i % 1_000 + 1 };
            [i, i % 5, i % users + 1, skew]
                .map(|v| Value::Integer(v as i64))
                .to_vec()
        });
        let def = TableDef {
            name,
            columns: &columns,
            indexes: &indexes,
        };
        tx.load_table(&def, rows).unwrap();
    }
    for (name, m) in [("users", n / 3), ("users_t", n / 30)] {
        let columns = [int("id"), int("g")];
        let indexes = [
            Index::primary(format!("{name}_pkey"), &["id"]),
            Index::new(format!("{name}_g"), &["g"]),
        ];
        let rows =
            (1..=m).map(|i| vec![Value::Integer(i as i64), Value::Integer((i % 100) as i64)]);
        let def = TableDef {
            name,
            columns: &columns,
            indexes: &indexes,
        };
        tx.load_table(&def, rows).unwrap();
    }
    for (name, m) in [("rates", 5u64), ("kinds", 10)] {
        let columns = [int("k"), int("v")];
        let indexes = [
            Index::primary(format!("{name}_pkey"), &["k"]),
            Index::new(format!("{name}_v"), &["v"]),
        ];
        let rows = (0..m).map(|i| vec![Value::Integer(i as i64), Value::Integer(i as i64)]);
        let def = TableDef {
            name,
            columns: &columns,
            indexes: &indexes,
        };
        tx.load_table(&def, rows).unwrap();
    }
    tx.commit().unwrap();
}

/// Sets the most the process has held back to what it holds now, where Linux can
/// (`/proc/self/clear_refs`), so that [`memory`]'s second number is the peak since.
fn reset_peak() {
    let _ = std::fs::write("/proc/self/clear_refs", "5");
}

/// What the process holds and has held at most, from `/proc/self/status` (`VmRSS` and
/// `VmHWM`, in KiB), where there is one.
fn memory() -> Option<(u64, u64)> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let field = |name: &str| -> Option<u64> {
        let line = status.lines().find(|l| l.starts_with(name))?;
        line.split_whitespace().nth(1)?.parse().ok()
    };
    Some((field("VmRSS:")?, field("VmHWM:")?))
}

/// The statistics of `short` (a table a tenth as long) given to the long table whose
/// indexes are named `from` in place of `to`: the long table as analysed at a tenth of its
/// rows.
fn renamed(short: &tables::Statistics, indexes: &[(&str, &str)]) -> tables::Statistics {
    let entries: Vec<(&str, Vec<u64>)> = (indexes.iter())
        .filter_map(|(from, to)| short.values(from).map(|v| (*to, v.to_vec())))
        .collect();
    let refs: Vec<(&str, &[u64])> = entries.iter().map(|(n, v)| (*n, v.as_slice())).collect();
    tables::Statistics::given(short.rows(), &refs)
}

/// The ways of a join of `table` (written first) and `orders`: as chosen, not analysed
/// and analysed; analysed at a tenth of their rows (`grown`, each source's statistics in
/// the order written); and in each order with its reads chosen and with lookups, analysed.
fn analysed_ways(grown: Vec<Option<tables::Statistics>>) -> Vec<Way> {
    use crate::sql::plan::Analysed;
    let mut ways = vec![
        Way::new("analysed", Choices::default()),
        Way::new(
            "not analysed",
            Choices {
                statistics: Some(Analysed::Ignored),
                ..Choices::default()
            },
        ),
        Way::new(
            "grown",
            Choices {
                statistics: Some(Analysed::Given(grown)),
                ..Choices::default()
            },
        ),
    ];
    for order in [[0, 1], [1, 0]] {
        for (reads, name) in [(Reads::Chosen, "chosen reads"), (Reads::Lookups, "lookups")] {
            ways.push(Way::new(
                &format!("{order:?} {name}"),
                Choices {
                    order: LoopOrder::Given(order.to_vec()),
                    reads,
                    counts: Some(Counts::Chosen),
                    pick: Some(Pick::Chosen),
                    statistics: Some(Analysed::Read),
                    ..Choices::default()
                },
            ));
        }
    }
    ways
}

#[test]
#[ignore = "a measurement, run by hand: docs/sql-statistics-plan.md, section 9"]
fn sql_costs_part_three() {
    let sizes: Vec<u64> = std::env::var("SQL_COSTS_ROWS")
        .unwrap_or_else(|_| "100000,1000000".to_string())
        .split(',')
        .map(|s| s.trim().parse().unwrap())
        .collect();
    let root = std::env::var("SQL_COSTS_DIR").map_or_else(|_| std::env::temp_dir(), Into::into);
    for n in sizes {
        let dir = root.join(format!("sql-costs-three-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = LocalConfig {
            registry: crate::model::registry(),
            ..LocalConfig::single()
        };
        let magoi = Magoi::local(&dir, config).unwrap();
        magoi
            .create_partition("bench", tables::KIND, TreeCaps::DEFAULT)
            .unwrap();
        let partition = magoi.partition("bench").unwrap();
        let db = Db::new(&partition).unwrap();
        let started = Instant::now();
        load_three(&db, n);
        println!();
        println!("== {n} rows, loaded in {:?}", started.elapsed());
        let tx = db.begin().unwrap();
        let c = tx.table("c").unwrap().unwrap();
        let unit = (0..3)
            .map(|_| {
                let started = Instant::now();
                let walked = tx.rows(&c, 0).unwrap().count();
                assert_eq!(walked as u64, n);
                started.elapsed() / n as u32
            })
            .min()
            .unwrap();
        println!("   a row walked: {unit:?}");
        drop(tx);
        // `ANALYZE` itself: `c`, of five indexes, three times, each in a transaction of its
        // own, timed with its write and its commit apart; and the memory the process holds
        // and has held at most around one. What it holds is every row's values in the
        // columns an index names: five INTEGERs a row here.
        for round in 0..ROUNDS {
            reset_peak();
            let before = memory();
            let mut tx = db.begin().unwrap();
            let c = tx.table("c").unwrap().unwrap();
            let started = Instant::now();
            let found = tx.analyze(&c).unwrap();
            let analysed = started.elapsed();
            let started = Instant::now();
            tx.commit().unwrap();
            let committed = started.elapsed();
            let after = memory();
            let held = n as usize
                * (5 * std::mem::size_of::<Value>() + std::mem::size_of::<(u64, Vec<Value>)>());
            println!(
                "   ANALYZE c, round {round}: {analysed:?} ({:.1} rows walked a row), commit \
                 {committed:?}; values held {:.1} MiB by their sizes; memory before {before:?}, \
                 after {after:?} KiB (RSS, high water); {:?}",
                analysed.as_secs_f64() / unit.as_secs_f64() / n as f64,
                held as f64 / (1 << 20) as f64,
                ["c_p", "c_q", "c_w", "c_z"].map(|i| found.values(i).unwrap()[0]),
            );
        }
        // Every other table analysed, committed, once: what the joins' plans read.
        let mut tx = db.begin().unwrap();
        for name in ["orders", "orders_t", "users", "users_t", "rates", "kinds"] {
            let table = tx.table(name).unwrap().unwrap();
            let started = Instant::now();
            tx.analyze(&table).unwrap();
            println!("   ANALYZE {name}: {:?}", started.elapsed());
        }
        tx.commit().unwrap();
        // The long tables as analysed at a tenth of their rows.
        let tx = db.begin().unwrap();
        let statistics = |name: &str| {
            let table = tx.table(name).unwrap().unwrap();
            tx.statistics(&table).unwrap().unwrap()
        };
        let orders = renamed(
            &statistics("orders_t"),
            &[
                ("orders_t_pkey", "orders_pkey"),
                ("orders_t_status", "orders_status"),
                ("orders_t_user", "orders_user"),
                ("orders_t_skew", "orders_skew"),
            ],
        );
        let users = renamed(
            &statistics("users_t"),
            &[("users_t_pkey", "users_pkey"), ("users_t_g", "users_g")],
        );
        let rates = statistics("rates");
        let kinds = statistics("kinds");
        drop(tx);
        // A join through a column of many rows a value (a status), of few (a key of another
        // table) and of a skewed one (half its rows of one value).
        let joins = [
            (
                "7a, a status: 5 values",
                "SELECT count(*) FROM rates r JOIN orders o ON o.status = r.k".to_string(),
                rates.clone(),
            ),
            (
                "7b, a status, one rate",
                "SELECT count(*) FROM rates r JOIN orders o ON o.status = r.k WHERE r.v = 2"
                    .to_string(),
                rates.clone(),
            ),
            (
                "7c, a key of users: 3 orders a user",
                "SELECT count(*) FROM users u JOIN orders o ON o.user_id = u.id WHERE u.g = 7"
                    .to_string(),
                users.clone(),
            ),
            (
                "7d, a key of users, a range of them",
                format!(
                    "SELECT count(*) FROM users u JOIN orders o ON o.user_id = u.id WHERE u.id < {}",
                    n / 30
                ),
                users.clone(),
            ),
            (
                "7e, skewed: half its rows 0",
                "SELECT count(*) FROM kinds k JOIN orders o ON o.skew = k.k".to_string(),
                kinds.clone(),
            ),
            (
                "7f, skewed, the common value",
                "SELECT count(*) FROM kinds k JOIN orders o ON o.skew = k.k WHERE k.v = 0"
                    .to_string(),
                kinds.clone(),
            ),
            (
                "7g, skewed, a rare value",
                "SELECT count(*) FROM kinds k JOIN orders o ON o.skew = k.k WHERE k.v = 3"
                    .to_string(),
                kinds.clone(),
            ),
        ];
        for (label, text, first) in joins {
            let grown = vec![Some(first), Some(orders.clone())];
            measure(&db, label, &text, &analysed_ways(grown.clone()), unit);
            for way in &analysed_ways(grown)[1..3] {
                println!(
                    "   numbers ({}): {:?}",
                    way.name,
                    numbers_of(&db, &text, way)
                );
            }
        }
        drop(db);
        drop(partition);
        drop(magoi);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// The subquery-joins plan's measurement, part four (`docs/sql-subquery-joins-plan.md`,
/// section 20, step 5): the tables, `u` of `n` rows (`id`, `g` of 10 values), and `o` and
/// `oi` of `n * ratio` rows (`uid` the `u.id` of `ratio` rows each, spread over the table,
/// `f` of 10 values, `v` 0, 1 or 2), `oi` with an index on `uid` and one on `f`, `o` with
/// none but its key.
fn load_four(db: &Db<LocalConnector>, n: u64, ratio: u64) {
    let mut tx = db.begin().unwrap();
    let columns = [int("id"), int("g")];
    let indexes = [Index::primary("u_pkey", &["id"])];
    let rows = (1..=n).map(|i| [i, i % 10].map(|v| Value::Integer(v as i64)).to_vec());
    let def = TableDef {
        name: "u",
        columns: &columns,
        indexes: &indexes,
    };
    tx.load_table(&def, rows).unwrap();
    for name in ["o", "oi"] {
        let columns = [int("id"), int("uid"), int("f"), int("v")];
        let mut indexes = vec![Index::primary(format!("{name}_pkey"), &["id"])];
        if name == "oi" {
            indexes.push(Index::new("oi_uid", &["uid"]));
            indexes.push(Index::new("oi_f", &["f"]));
        }
        let rows = (1..=n * ratio).map(|i| {
            [i, (i - 1) % n + 1, (i * 7) % 10, i % 3]
                .map(|v| Value::Integer(v as i64))
                .to_vec()
        });
        let def = TableDef {
            name,
            columns: &columns,
            indexes: &indexes,
        };
        tx.load_table(&def, rows).unwrap();
    }
    tx.commit().unwrap();
}

/// The statements of part four, each with its label: the five forms, correlated on a
/// column of many values (`uid = u.id`) and of few (`f = u.g`), on `o` (no index on it) and
/// `oi` (one), plain, under a `WHERE` that keeps one outer row, and under a `LIMIT` with no
/// sort key.
fn statements_four() -> Vec<(String, String)> {
    let mut out = Vec::new();
    for table in ["o", "oi"] {
        for (k, c, values) in [("uid", "id", "many"), ("f", "g", "few")] {
            let correlated = format!("FROM {table} o WHERE o.{k} = u.{c}");
            let forms = [
                (
                    "EXISTS",
                    format!("SELECT u.id FROM u WHERE EXISTS (SELECT 1 {correlated} AND o.v = 1)"),
                ),
                (
                    "NOT EXISTS",
                    format!(
                        "SELECT u.id FROM u WHERE NOT EXISTS (SELECT 1 {correlated} AND o.v = 1)"
                    ),
                ),
                (
                    "IN",
                    format!("SELECT u.id FROM u WHERE u.g IN (SELECT o.v {correlated})"),
                ),
                (
                    "NOT IN",
                    format!("SELECT u.id FROM u WHERE u.g NOT IN (SELECT o.v {correlated})"),
                ),
                (
                    "count",
                    format!("SELECT u.id, (SELECT count(*) {correlated}) FROM u"),
                ),
            ];
            for (form, text) in forms {
                let label = format!("{form}, {values} values, {table}");
                let one = match text.contains("FROM u WHERE") {
                    true => text.replacen("FROM u WHERE", "FROM u WHERE u.id = 7 AND", 1),
                    false => format!("{text} WHERE u.id = 7"),
                };
                out.push((label.clone(), text.clone()));
                out.push((format!("{label}, one outer row"), one));
                out.push((format!("{label}, LIMIT 10"), format!("{text} LIMIT 10")));
            }
        }
    }
    out
}

/// Part four (`docs/sql-subquery-joins-plan.md`, section 20, step 5): each statement of
/// [`statements_four`], at each size of `u` (`SQL_COSTS_ROWS`, default `1000,100000`) and
/// each ratio of the inner tables to it (`SQL_COSTS_RATIOS`, default `10,100`; none past
/// 10,000,000 rows), timed as it is (`Weigh::Never`) and made a join (`Weigh::Always`),
/// beside what the rule and the estimate take and the two costs the estimate weighed. A way
/// whose estimate passes `SQL_COSTS_BUDGET` rows walked (default 3e9) is not run, and one
/// whose first run passes `SQL_COSTS_CUTOFF` seconds (default 20) is run once.
/// `SQL_COSTS_ONLY=<text>` runs the statements whose labels hold it.
#[test]
#[ignore = "a measurement, run by hand: docs/sql-subquery-joins-plan.md, section 20, step 5"]
fn sql_costs_part_four() {
    use crate::sql::exec::note::{self, Rule};
    use crate::sql::plan::Weigh;
    use crate::sql::plan::sub::WEIGHED;
    let list = |name: &str, default: &str| -> Vec<u64> {
        std::env::var(name)
            .unwrap_or_else(|_| default.to_string())
            .split(',')
            .map(|s| s.trim().parse().unwrap())
            .collect()
    };
    let sizes = list("SQL_COSTS_ROWS", "1000,100000");
    let ratios = list("SQL_COSTS_RATIOS", "10,100");
    let budget: f64 = std::env::var("SQL_COSTS_BUDGET")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3e9);
    let only = std::env::var("SQL_COSTS_ONLY").ok();
    let cutoff = Duration::from_secs(
        std::env::var("SQL_COSTS_CUTOFF")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(20),
    );
    let root = std::env::var("SQL_COSTS_DIR").map_or_else(|_| std::env::temp_dir(), Into::into);
    let weighing = |weigh| Choices {
        weigh: Some(weigh),
        ..Choices::default()
    };
    for &n in &sizes {
        for &ratio in &ratios {
            if n * ratio > 10_000_000 {
                continue;
            }
            let dir = root.join(format!("sql-costs-four-{}-{n}-{ratio}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let config = LocalConfig {
                registry: crate::model::registry(),
                ..LocalConfig::single()
            };
            let magoi = Magoi::local(&dir, config).unwrap();
            magoi
                .create_partition("bench", tables::KIND, TreeCaps::DEFAULT)
                .unwrap();
            let partition = magoi.partition("bench").unwrap();
            let db = Db::new(&partition).unwrap();
            let started = Instant::now();
            load_four(&db, n, ratio);
            println!();
            println!(
                "== u of {n} rows, o and oi of {} rows, loaded in {:?}",
                n * ratio,
                started.elapsed()
            );
            let tx = db.begin().unwrap();
            let o = tx.table("o").unwrap().unwrap();
            let unit = (0..3)
                .map(|_| {
                    let started = Instant::now();
                    let walked = tx.rows(&o, 0).unwrap().count();
                    assert_eq!(walked as u64, n * ratio);
                    started.elapsed() / (n * ratio) as u32
                })
                .min()
                .unwrap();
            println!("   a row walked: {unit:?}");
            drop(tx);
            for (label, text) in statements_four() {
                if only.as_ref().is_some_and(|o| !label.contains(o.as_str())) {
                    continue;
                }
                let tx = db.begin().unwrap();
                let made = |choices: &Choices| {
                    let prepared = sql::prepare(&text).unwrap();
                    note::rules();
                    sql::create_plan_with(&tx, &prepared, &Params::new(), choices)
                        .unwrap_or_else(|e| panic!("{text}: {e:?}"));
                    let rules = note::rules();
                    [Rule::SubSet, Rule::SubAnti, Rule::SubGrouped]
                        .iter()
                        .any(|r| rules[*r as usize] > 0)
                };
                let rule = made(&weighing(Weigh::Rule));
                let always = made(&weighing(Weigh::Always));
                WEIGHED.take();
                let chosen = made(&weighing(Weigh::Chosen));
                let weighed = WEIGHED.take();
                // Weighed against the budget without its `LIMIT`, which a statement of few
                // rows does not reach.
                let as_it_is = {
                    let whole = text.replace(" LIMIT 10", "");
                    let explain = sql::prepare(&format!("EXPLAIN ESTIMATE {whole}")).unwrap();
                    let never = weighing(Weigh::Never);
                    let plan =
                        sql::create_plan_with(&tx, &explain, &Params::new(), &never).unwrap();
                    crate::sql::plan::estimate::of(&plan.0).cost
                };
                drop(tx);
                let take = |set: bool| if set { "the set" } else { "the runs" };
                println!();
                println!("-- {label}: {text}");
                println!(
                    "   the rule takes {}, the estimate {} (as it is, and with the set: \
                     {weighed:?}); as it is estimated {as_it_is:.0}",
                    take(rule),
                    take(chosen),
                );
                // A set of `n` values held and tried for each of `n` rows, past 100,000 rows:
                // `NOT EXISTS`'s, run once, took 1.3e9 rows walked; the others like it are not
                // run again (`SQL_COSTS_HELD=run` runs them).
                let held = n >= 100_000
                    && label.contains("many values")
                    && (label.starts_with("NOT EXISTS")
                        || (!label.contains("LIMIT")
                            && (label.starts_with("NOT IN") || label.starts_with("count"))))
                    && !label.contains("one outer row");
                // `SQL_COSTS_PLAN_ONLY=1`: what the rule and the estimate take, nothing run.
                if std::env::var("SQL_COSTS_PLAN_ONLY").is_ok() {
                    continue;
                }
                let mut ways = vec![Way::new("set (Always)", weighing(Weigh::Always))];
                if held && std::env::var("SQL_COSTS_HELD").ok().as_deref() != Some("run") {
                    println!(
                        "   set: not run, a held set of {n} values tried for each of {n} rows"
                    );
                    ways.clear();
                } else if !always {
                    println!("   set: none made, its estimate past HOLD_BYTES (undone)");
                    ways.clear();
                }
                // The runs a kept answer saves: with few values, ten keys, not a run a row.
                let kept = match label.contains("few values") && !label.contains("one outer") {
                    true => 10.0 / n as f64,
                    false => 1.0,
                };
                if as_it_is * kept <= budget {
                    ways.insert(0, Way::new("as it is (Never)", weighing(Weigh::Never)));
                } else {
                    println!("   as it is: not run, estimated past {budget:.0} rows walked");
                }
                let mut results = Vec::new();
                for way in &ways {
                    let mut times = Vec::new();
                    let mut last = (0, String::new());
                    for _ in 0..ROUNDS {
                        let (took, rows, reads) = once(&db, &text, way);
                        times.push(took);
                        last = (rows, reads);
                        // A run past the cutoff is run once.
                        if took > cutoff {
                            break;
                        }
                    }
                    let least = *times.iter().min().unwrap();
                    let most = *times.iter().max().unwrap();
                    results.push((way.name.clone(), least, most, last.0, last.1));
                }
                let Some(fastest) = results.iter().map(|r| r.1).min() else {
                    continue;
                };
                for (name, least, most, rows, reads) in &results {
                    let walked = |d: &Duration| d.as_secs_f64() / unit.as_secs_f64();
                    println!(
                        "   {name:<18} {:>12.0} - {:>12.0} rows walked  x{:<6.2} {rows:>8} \
                         rows  {reads}",
                        walked(least),
                        walked(most),
                        least.as_secs_f64() / fastest.as_secs_f64(),
                    );
                }
            }
            drop(db);
            drop(partition);
            drop(magoi);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

// ---------------------------------------------------------------------------------------
// The heuristics plan's measurement, part five (`docs/sql-heuristics-plan.md`, section 10,
// step 2): the parts, what one read, one search or one hold costs, in rows walked, at each
// of `SQL_COSTS_ROWS` (default `100000,300000,1000000,3000000`), each line fresh and warm,
// in `ROUNDS` rounds, the least and greatest. Run by hand on the laptop server as the parts
// before are:
//
//     SQL_COSTS_DIR=<dir> cargo test --release -p db --lib sql_costs_part_five -- --ignored --nocapture
//
// `SQL_COSTS_OPS` gives the calls of a line that is a mean (default 2,000), and
// `SQL_COSTS_ONLY` a list of the groups run (`small`, `random`, `search`, `side`,
// `crossing`, `passes`, `lookup`, `hold`), every one by default.
//
// - **Fresh**: in a transaction of its own, begun untimed and an index's length read in it
//   untimed, as a statement planned and run alone meets the table: its tree's nodes not yet
//   read in the transaction, the block client's cache of 16 MiB as the lines before left it.
// - **Warm**: in the round's transaction, after an untimed walk of the whole table in it.

/// The values of `few` in part five's `c`.
const FEW_FIVE: u64 = 100;

/// The crossing's spacings: 1 row in each.
const SPACINGS_FIVE: [u64; 8] = [4, 8, 16, 32, 64, 128, 256, 512];

/// The runs of ids side by side.
const SIDE: [u64; 7] = [1, 2, 4, 8, 16, 32, 64];

/// The sizes of `ta` and `tb`, around `COUNTED_ROWS` and past it.
const SMALL_FIVE: [u64; 6] = [100, 300, 1_000, 3_000, 10_000, 30_000];

/// The outer rows of the lookup line.
const OUTER: u64 = 1_000;

/// A read of some ids of a table in a transaction.
type ReadFive = fn(&tables::Tx<LocalConnector>, &tables::Table, &[u64]);

/// The key of row `i` an index is searched for.
type KeyOf = fn(u64) -> Vec<Value>;

/// SplitMix64's mixing of `i`: a bijection, so distinct for each `i`.
fn mix(i: u64) -> u64 {
    let mut z = i.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Row `i` of part five's `c`, as the counts plan's part one's (`src/bin/load/sql_costs.rs`):
/// `few` of 100 values at random, `many` distinct, `t` twelve random letters.
fn row_five(i: u64) -> Vec<Value> {
    let mut letters = mix(i ^ 0x5555_5555);
    let t: String = (0..12)
        .map(|_| {
            let c = char::from(b'a' + (letters % 26) as u8);
            letters /= 26;
            c
        })
        .collect();
    vec![
        Value::Integer(i as i64),
        Value::Integer((mix(i ^ 0xAAAA) % FEW_FIVE) as i64),
        Value::Integer(mix(i) as i64 >> 1),
        Value::text(t),
    ]
}

/// The searches of part five: a name, the index, and the key of row `i` searched for.
const SEARCHES: [(&str, &str, KeyOf); 6] = [
    ("the INTEGER key", "c_pkey", |i| {
        vec![Value::Integer(i as i64)]
    }),
    ("few", "c_few", |i| vec![row_five(i)[1].clone()]),
    ("many", "c_many", |i| vec![row_five(i)[2].clone()]),
    ("t, TEXT, no prefix", "c_t", |i| {
        vec![row_five(i)[3].clone()]
    }),
    ("(few, many), few alone", "c_few_many", |i| {
        vec![row_five(i)[1].clone()]
    }),
    ("(few, many), both", "c_few_many", |i| {
        let r = row_five(i);
        vec![r[1].clone(), r[2].clone()]
    }),
];

/// The tables of part five, `n` the long ones' rows: `c` (`id`, `few`, `many`, `t`), as the
/// counts plan's part one's, an index on each and one on `(few, many)`; `g` (`r1` to `r64`,
/// `rK` the id over `K`, so that each value's `K` rows lie side by side), an index on each;
/// `go`, `OUTER` rows, `vK` spread over `g`'s values of `rK`; `orders` (the statistics
/// plan's part three's width) and `rates` (5 rows).
fn load_five(db: &Db<LocalConnector>, n: u64) {
    let mut tx = db.begin().unwrap();
    let columns = [
        int("id"),
        int("few"),
        int("many"),
        Column::new("t", Type::Text).not_null(),
    ];
    let indexes = [
        Index::primary("c_pkey", &["id"]),
        Index::new("c_few", &["few"]),
        Index::new("c_many", &["many"]),
        Index::new("c_t", &["t"]),
        Index::new("c_few_many", &["few", "many"]),
    ];
    let def = TableDef {
        name: "c",
        columns: &columns,
        indexes: &indexes,
    };
    tx.load_table(&def, (1..=n).map(row_five)).unwrap();
    let names: Vec<String> = SIDE.iter().map(|k| format!("r{k}")).collect();
    let mut columns = vec![int("id")];
    columns.extend(names.iter().map(|name| int(name)));
    let mut indexes = vec![Index::primary("g_pkey", &["id"])];
    indexes.extend((names.iter()).map(|name| Index::new(format!("g_{name}"), &[name.as_str()])));
    let rows = (1..=n).map(|i| {
        let mut row = vec![Value::Integer(i as i64)];
        row.extend(SIDE.iter().map(|k| Value::Integer((i / k) as i64)));
        row
    });
    let def = TableDef {
        name: "g",
        columns: &columns,
        indexes: &indexes,
    };
    tx.load_table(&def, rows).unwrap();
    let names: Vec<String> = SIDE.iter().map(|k| format!("v{k}")).collect();
    let mut columns = vec![int("id")];
    columns.extend(names.iter().map(|name| int(name)));
    let indexes = [Index::primary("go_pkey", &["id"])];
    let rows = (0..OUTER).map(|i| {
        let mut row = vec![Value::Integer(i as i64)];
        // A value of `rK` whose `K` rows are all there, from 1, spread over the table.
        row.extend((SIDE.iter()).map(|k| Value::Integer((1 + i * (n / k - 2) / OUTER) as i64)));
        row
    });
    let def = TableDef {
        name: "go",
        columns: &columns,
        indexes: &indexes,
    };
    tx.load_table(&def, rows).unwrap();
    let columns = [int("id"), int("status"), int("user_id"), int("skew")];
    let indexes = [
        Index::primary("orders_pkey", &["id"]),
        Index::new("orders_status", &["status"]),
        Index::new("orders_user", &["user_id"]),
        Index::new("orders_skew", &["skew"]),
    ];
    let users = (n / 3).max(1);
    let rows = (1..=n).map(|i| {
        let skew = if i % 2 == 0 { 0 } else { i % 1_000 + 1 };
        [i, i % 5, i % users + 1, skew]
            .map(|v| Value::Integer(v as i64))
            .to_vec()
    });
    let def = TableDef {
        name: "orders",
        columns: &columns,
        indexes: &indexes,
    };
    tx.load_table(&def, rows).unwrap();
    let columns = [int("k"), int("v")];
    let indexes = [Index::primary("rates_pkey", &["k"])];
    let rows = (0..5).map(|i| vec![Value::Integer(i), Value::Integer(i)]);
    let def = TableDef {
        name: "rates",
        columns: &columns,
        indexes: &indexes,
    };
    tx.load_table(&def, rows).unwrap();
    // `one`, `rates`' first row alone: an outer row for `orders` held, so that holding is
    // told apart from its tries.
    let indexes = [Index::primary("one_pkey", &["k"])];
    let rows = std::iter::once(vec![Value::Integer(0), Value::Integer(0)]);
    let def = TableDef {
        name: "one",
        columns: &columns,
        indexes: &indexes,
    };
    tx.load_table(&def, rows).unwrap();
    tx.commit().unwrap();
}

/// `ta<m>` and `tb<m>` of part two, at `SMALL_FIVE`'s sizes.
fn load_small(db: &Db<LocalConnector>) {
    let mut tx = db.begin().unwrap();
    for m in SMALL_FIVE {
        let columns = [int("id"), int("p"), int("q")];
        let indexes = [
            Index::primary(format!("ta{m}_pkey"), &["id"]),
            Index::new(format!("ta{m}_p"), &["p"]),
            Index::new(format!("ta{m}_q"), &["q"]),
        ];
        let rows = (1..=m).map(|i| {
            [i, i % 10, i % 1_000]
                .map(|v| Value::Integer(v as i64))
                .to_vec()
        });
        let name = format!("ta{m}");
        let def = TableDef {
            name: &name,
            columns: &columns,
            indexes: &indexes,
        };
        tx.load_table(&def, rows).unwrap();
        let columns = [
            int("id"),
            int("p"),
            int("q"),
            Column::new("s", Type::Text).not_null(),
        ];
        let indexes = [
            Index::primary(format!("tb{m}_pkey"), &["id"]),
            Index::new(format!("tb{m}_p"), &["p"]),
            Index::new(format!("tb{m}_s"), &["s"]),
            Index::new(format!("tb{m}_pq"), &["p", "q"]),
        ];
        let rows = (1..=m).map(|i| {
            let ints = [i, i % 10, i % 1_000].map(|v| Value::Integer(v as i64));
            let mut row = ints.to_vec();
            row.push(Value::text(letters(i)));
            row
        });
        let name = format!("tb{m}");
        let def = TableDef {
            name: &name,
            columns: &columns,
            indexes: &indexes,
        };
        tx.load_table(&def, rows).unwrap();
    }
    tx.commit().unwrap();
}

/// A system of the single shape in a directory of its own under `SQL_COSTS_DIR`: the
/// directory, the system, and a handle on its partition of tables.
fn system_five(name: &str) -> (std::path::PathBuf, Magoi, Db<LocalConnector>) {
    let root: std::path::PathBuf =
        std::env::var("SQL_COSTS_DIR").map_or_else(|_| std::env::temp_dir(), Into::into);
    let dir = root.join(format!("sql-costs-five-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let config = LocalConfig {
        registry: crate::model::registry(),
        ..LocalConfig::single()
    };
    let magoi = Magoi::local(&dir, config).unwrap();
    magoi
        .create_partition("bench", tables::KIND, TreeCaps::DEFAULT)
        .unwrap();
    let partition = magoi.partition("bench").unwrap();
    let db = Db::new(&partition).unwrap();
    (dir, magoi, db)
}

/// The whole of `table` walked in `tx`, and the time of a row.
fn walk_whole(tx: &tables::Tx<LocalConnector>, table: &tables::Table, n: u64) -> Duration {
    let started = Instant::now();
    let mut walked = 0;
    for row in tx.rows(table, 0).unwrap() {
        row.unwrap();
        walked += 1;
    }
    let took = started.elapsed();
    assert_eq!(walked as u64, n);
    took / n as u32
}

/// One walk of `Tx::rows` from the first of `ids` (sorted) to the last, keeping the rows
/// they name, as the executor's walk does.
fn walk_five(tx: &tables::Tx<LocalConnector>, table: &tables::Table, ids: &[u64]) {
    let (Some(&first), Some(&last)) = (ids.first(), ids.last()) else {
        return;
    };
    let mut next = ids.iter().peekable();
    let mut kept = 0;
    for item in tx.rows(table, first).unwrap() {
        let (id, _) = item.unwrap();
        if next.peek() == Some(&&id) {
            next.next();
            kept += 1;
        }
        if id >= last {
            break;
        }
    }
    assert_eq!(kept, ids.len());
}

/// `ids` read each by `Tx::get`, in the order given.
fn get_five(tx: &tables::Tx<LocalConnector>, table: &tables::Table, ids: &[u64]) {
    for &id in ids {
        tx.get(table, id).unwrap().expect("the row is there");
    }
}

/// A transaction of `db` begun, and the length of `index` read in it, untimed: fresh.
fn fresh_five(
    db: &Db<LocalConnector>,
    table: &tables::Table,
    index: &str,
) -> tables::Tx<LocalConnector> {
    let tx = db.begin().unwrap();
    tx.index_len(table, index).unwrap();
    tx
}

/// `op`'s time.
fn timed_five(op: impl FnOnce()) -> Duration {
    let started = Instant::now();
    op();
    started.elapsed()
}

/// The least and greatest of `values`.
fn edges(values: impl Iterator<Item = f64>) -> (f64, f64) {
    values.fold((f64::INFINITY, 0.0), |(least, most), v| {
        (least.min(v), most.max(v))
    })
}

/// Each line's time in each round, in the order first put, with the reads it is the time
/// of, so that it is shown a read's.
#[derive(Default)]
struct LinesFive {
    lines: Vec<(String, f64, [Option<Duration>; ROUNDS])>,
}

impl LinesFive {
    fn put(&mut self, label: &str, reads: f64, round: usize, took: Duration) {
        match self.lines.iter_mut().find(|(l, ..)| l == label) {
            Some((_, _, rounds)) => rounds[round] = Some(took),
            None => {
                let mut rounds = [None; ROUNDS];
                rounds[round] = Some(took);
                self.lines.push((label.to_string(), reads, rounds));
            }
        }
    }

    /// Each line's rounds in rows walked a read (its time over its reads and the unit),
    /// the least and the greatest.
    fn print(&self, unit: Duration) {
        for (label, reads, rounds) in &self.lines {
            let walked: Vec<f64> = (rounds.iter().flatten())
                .map(|t| t.as_secs_f64() / reads / unit.as_secs_f64())
                .collect();
            let (least, most) = edges(walked.iter().copied());
            let shown: Vec<String> = walked.iter().map(|w| format!("{w:.1}")).collect();
            println!(
                "   {label:<46} {least:>9.1} - {most:>9.1}   ({})",
                shown.join(" ")
            );
        }
    }

    /// The least and greatest of `label`'s rounds over `other`'s, round by round.
    fn ratio(&self, label: &str, other: &str) -> Option<(f64, f64)> {
        let find = |l: &str| self.lines.iter().find(|(x, ..)| x == l).map(|(_, _, r)| *r);
        let (a, b) = (find(label)?, find(other)?);
        let ratios = (a.iter().zip(&b))
            .filter_map(|(a, b)| Some(a.as_ref()?.as_secs_f64() / b.as_ref()?.as_secs_f64()));
        Some(edges(ratios))
    }
}

/// `text` planned by `way` and run with `factor` and a budget for held rows of `budget`, in
/// a transaction of its own: its time from the plan to the last row.
fn once_five(db: &Db<LocalConnector>, text: &str, way: &Way, factor: u64, budget: u64) -> Duration {
    let mut tx = db.begin().unwrap();
    let prepared = sql::prepare(text).unwrap();
    let started = Instant::now();
    let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &way.choices)
        .unwrap_or_else(|e| panic!("{text}: {e:?}"));
    exec::run_held(&mut tx, plan, factor, budget).unwrap_or_else(|e| panic!("{text}: {e:?}"));
    started.elapsed()
}

/// `text` run `ROUNDS` times by `way`, with `factor` and `budget`: the least and greatest of
/// its time over `reads` and `unit`, in rows walked.
fn rounds_five(
    db: &Db<LocalConnector>,
    text: &str,
    way: &Way,
    (factor, budget): (u64, u64),
    reads: u64,
    unit: Duration,
) -> (f64, f64) {
    let walked = (0..ROUNDS).map(|_| {
        let took = once_five(db, text, way, factor, budget);
        took.as_secs_f64() / reads as f64 / unit.as_secs_f64()
    });
    edges(walked)
}

/// Part five's lines of `ta` and `tb` (`COUNT_TIMES`): the rule, counted and each read
/// forced, as part two's 4c, 4d and 4e, in a system of their own.
fn small_five() {
    let (dir, magoi, db) = system_five("small");
    load_small(&db);
    let last = SMALL_FIVE[SMALL_FIVE.len() - 1];
    let unit = {
        let tx = db.begin().unwrap();
        let t = tx.table(&format!("ta{last}")).unwrap().unwrap();
        (0..3).map(|_| walk_whole(&tx, &t, last)).min().unwrap()
    };
    println!();
    println!("== ta and tb, a row walked {unit:?} (ta{last})");
    for m in SMALL_FIVE {
        let text = format!("SELECT id FROM ta{m} WHERE p = 3 AND q = 7");
        measure(
            &db,
            &format!("4c, ta{m}"),
            &text,
            &one_table_counted(),
            unit,
        );
        let text = format!("SELECT id FROM tb{m} WHERE p = 3 AND s = '{}'", letters(13));
        let label = format!("4d, tb{m}, s");
        measure(&db, &label, &text, &one_table_counted(), unit);
        let text = format!("SELECT id FROM tb{m} WHERE p = 3 AND q < 5 AND s > 'm'");
        let label = format!("4e, tb{m}, the rule right");
        measure(&db, &label, &text, &one_table_counted(), unit);
    }
    drop(db);
    drop(magoi);
    let _ = std::fs::remove_dir_all(&dir);
}

/// One round of part five's lines of reads of `c`, each a read of its own, fresh and warm:
/// rows at random, the searches and counts, runs of ids side by side and the crossing.
fn round_five(
    db: &Db<LocalConnector>,
    c: &tables::Table,
    n: u64,
    (round, ops): (usize, usize),
    runs: &dyn Fn(&str) -> bool,
    below: &mut dyn FnMut(u64) -> u64,
    lines: &mut LinesFive,
) {
    let cached = db.clone().with_probe_cache(true);
    let tx = db.begin().unwrap();
    // Rows at random by `Tx::get` (`choose::probe`).
    if runs("random") {
        let fresh = (0..ops)
            .map(|_| {
                let id = 1 + below(n);
                let tx = fresh_five(db, c, "c_pkey");
                timed_five(|| get_five(&tx, c, &[id]))
            })
            .sum::<Duration>();
        lines.put("a row at random, fresh", ops as f64, round, fresh);
        walk_whole(&tx, c, n);
        let warm = (0..ops)
            .map(|_| {
                let id = 1 + below(n);
                timed_five(|| get_five(&tx, c, &[id]))
            })
            .sum::<Duration>();
        lines.put("a row at random, warm", ops as f64, round, warm);
    }
    // The searches and counts (`SEARCH`, the probes, a count's price): a search is
    // `index_range` opened and its first id read, as the executor's read begins; fresh
    // with the cache of probed rows off and on (`+c`).
    if runs("search") {
        for (name, index, key) in SEARCHES {
            let search = |tx: &tables::Tx<LocalConnector>, k: &[Value]| {
                let mut ids =
                    (tx.index_range(c, index, Bound::Included(k), Bound::Included(k))).unwrap();
                ids.next().expect("a row").unwrap();
            };
            let count = |tx: &tables::Tx<LocalConnector>, k: &[Value]| {
                let counted =
                    (tx.index_count(c, index, Bound::Included(k), Bound::Included(k))).unwrap();
                assert!(counted > 0);
            };
            for (way, db) in [("fresh", db), ("fresh +c", &cached)] {
                let took = (0..ops)
                    .map(|_| {
                        let k = key(1 + below(n));
                        let tx = fresh_five(db, c, index);
                        timed_five(|| search(&tx, &k))
                    })
                    .sum::<Duration>();
                lines.put(&format!("search {name}, {way}"), ops as f64, round, took);
                let took = (0..ops)
                    .map(|_| {
                        let k = key(1 + below(n));
                        let tx = fresh_five(db, c, index);
                        timed_five(|| count(&tx, &k))
                    })
                    .sum::<Duration>();
                lines.put(&format!("count {name}, {way}"), ops as f64, round, took);
            }
            walk_whole(&tx, c, n);
            let took = (0..ops)
                .map(|_| {
                    let k = key(1 + below(n));
                    timed_five(|| search(&tx, &k))
                })
                .sum::<Duration>();
            lines.put(&format!("search {name}, warm"), ops as f64, round, took);
            let took = (0..ops)
                .map(|_| {
                    let k = key(1 + below(n));
                    timed_five(|| count(&tx, &k))
                })
                .sum::<Duration>();
            lines.put(&format!("count {name}, warm"), ops as f64, round, took);
        }
    }
    // Runs of ids side by side, by id and by a walk (the price of a walk's start), each
    // way first in alternate rounds, so that neither always reads what the other loaded.
    let mut ways: [(&str, ReadFive); 2] = [("by id", get_five), ("walk", walk_five)];
    if round % 2 == 1 {
        ways.reverse();
    }
    if runs("side") {
        for k in SIDE {
            let starts: Vec<u64> = (0..ops).map(|_| 1 + below(n - k)).collect();
            let ids = |s: u64| (s..s + k).collect::<Vec<u64>>();
            for (how, read) in ways {
                let took = (starts.iter())
                    .map(|&s| {
                        let tx = fresh_five(db, c, "c_pkey");
                        let ids = ids(s);
                        timed_five(|| read(&tx, c, &ids))
                    })
                    .sum::<Duration>();
                let label = format!("{k} side by side, {how}, fresh");
                lines.put(&label, ops as f64, round, took);
            }
            walk_whole(&tx, c, n);
            for (how, read) in ways {
                let took = (starts.iter())
                    .map(|&s| {
                        let ids = ids(s);
                        timed_five(|| read(&tx, c, &ids))
                    })
                    .sum::<Duration>();
                let label = format!("{k} side by side, {how}, warm");
                lines.put(&label, ops as f64, round, took);
            }
        }
    }
    // The counts plan's 1b's ids (`docs/sql-counts-plan.md`, its step 6): the rows of
    // `i % 1000 < 10`, in an index's order (by the value, then the id: ten passes over the
    // table, as `Ids::Any` reads them by id), sorted by id, and by a walk.
    if runs("passes") {
        let passes: Vec<u64> = (0..10u64)
            .flat_map(|v| (1..=n).filter(move |i| i % 1_000 == v))
            .collect();
        let mut sorted = passes.clone();
        sorted.sort_unstable();
        let ways: [(&str, ReadFive, &Vec<u64>); 3] = [
            ("by id, in the index's order", get_five, &passes),
            ("by id, sorted", get_five, &sorted),
            ("walk", walk_five, &sorted),
        ];
        for (way, read, ids) in ways {
            let tx = fresh_five(db, c, "c_pkey");
            let took = timed_five(|| read(&tx, c, ids));
            let label = format!("1b's ids, {way}, fresh");
            lines.put(&label, ids.len() as f64, round, took);
        }
        for (way, read, ids) in ways {
            walk_whole(&tx, c, n);
            let took = timed_five(|| read(&tx, c, ids));
            let label = format!("1b's ids, {way}, warm");
            lines.put(&label, ids.len() as f64, round, took);
        }
    }
    // The crossing: ids spread evenly and bunched in one run, by id and by a walk
    // (`BY_LENGTH`), each read fresh and after a whole walk (warm).
    if runs("crossing") {
        for spacing in SPACINGS_FIVE {
            let count = n / spacing;
            let spread: Vec<u64> = (0..count).map(|j| 1 + j * spacing).collect();
            let start = 1 + below(n - count);
            let bunched: Vec<u64> = (start..start + count).collect();
            for (how, ids) in [("spread", &spread), ("bunched", &bunched)] {
                for (way, read) in ways {
                    let tx = fresh_five(db, c, "c_pkey");
                    let took = timed_five(|| read(&tx, c, ids));
                    let label = format!("1 in {spacing} {how}, {way}, fresh");
                    lines.put(&label, count as f64, round, took);
                }
                for (way, read) in ways {
                    walk_whole(&tx, c, n);
                    let took = timed_five(|| read(&tx, c, ids));
                    let label = format!("1 in {spacing} {how}, {way}, warm");
                    lines.put(&label, count as f64, round, took);
                }
            }
        }
    }
}

/// Each spacing's and each run's reads by id over its walk, the least and greatest.
fn ratios_five(lines: &LinesFive, runs: &dyn Fn(&str) -> bool) {
    let mut pairs = Vec::new();
    if runs("crossing") {
        for spacing in SPACINGS_FIVE {
            for how in ["spread", "bunched"] {
                pairs.push(format!("1 in {spacing} {how}"));
            }
        }
    }
    if runs("side") {
        pairs.extend(SIDE.iter().map(|k| format!("{k} side by side")));
    }
    if !pairs.is_empty() {
        println!("   by id over the walk, least - greatest:");
    }
    for pair in pairs {
        for way in ["fresh", "warm"] {
            let by_id = format!("{pair}, by id, {way}");
            let walk = format!("{pair}, walk, {way}");
            if let Some((least, most)) = lines.ratio(&by_id, &walk) {
                let label = format!("{pair}, {way}");
                println!("   {label:<46} {least:>9.2} - {most:>9.2}");
            }
        }
    }
}

/// A lookup's ids side by side for each of `OUTER` rows, by id, by a walk and as the
/// executor chooses (its factor, with its span): rows walked an outer row.
fn lookups_five(db: &Db<LocalConnector>, unit: Duration) {
    println!(
        "   a lookup of k ids side by side for each of {OUTER} outer rows, rows walked a row:"
    );
    let lookups = Choices {
        order: LoopOrder::Given(vec![0, 1]),
        reads: Reads::Lookups,
        ..Choices::default()
    };
    let way = Way::new("lookups", lookups);
    for k in SIDE {
        let text = format!("SELECT count(*) FROM go JOIN g ON g.r{k} = go.v{k}");
        let mut shown = Vec::new();
        for (name, factor) in [("by id", 0), ("walk", u64::MAX), ("chosen", WALK_FACTOR)] {
            let (least, most) = rounds_five(db, &text, &way, (factor, HOLD_BYTES), OUTER, unit);
            shown.push(format!("{name} {least:.1} - {most:.1}"));
        }
        println!("   {k:>2} side by side: {}", shown.join("; "));
    }
}

/// Holding (`HOLD`): `orders` held against `rates` held, the same tries either way (each
/// order tried against 5 outer rows, or against 5 held rows), `orders` held for one outer
/// row (`one`), so that its tries, each a clone of a held row of `orders`' width, are told
/// apart from holding it, and `orders` read alone, not held; every held row kept (no
/// budget). Rows walked a row of `orders`.
fn holding_five(db: &Db<LocalConnector>, n: u64, unit: Duration) {
    println!("   holding, rows walked a row of orders:");
    let held = |order: Vec<usize>| {
        let choices = Choices {
            order: LoopOrder::Given(order),
            reads: Reads::Held,
            ..Choices::default()
        };
        Way::new("held", choices)
    };
    let text = "SELECT count(*) FROM rates JOIN orders ON orders.status = rates.k";
    let alone = "SELECT count(*) FROM orders";
    let one = "SELECT count(*) FROM one JOIN orders ON orders.status = one.k";
    for (name, text, way) in [
        (
            "orders alone, not held",
            alone,
            Way::new("alone", Choices::default()),
        ),
        ("orders outer, rates held (5 rows)", text, held(vec![1, 0])),
        ("rates outer, orders held (n rows)", text, held(vec![0, 1])),
        ("one outer, orders held (n rows)", one, held(vec![0, 1])),
    ] {
        let (least, most) = rounds_five(db, text, &way, (WALK_FACTOR, u64::MAX), n, unit);
        println!("   {name:<46} {least:>9.2} - {most:>9.2}");
    }
}

#[test]
#[ignore = "a measurement, run by hand: docs/sql-heuristics-plan.md, section 10, step 2"]
fn sql_costs_part_five() {
    let sizes: Vec<u64> = std::env::var("SQL_COSTS_ROWS")
        .unwrap_or_else(|_| "100000,300000,1000000,3000000".to_string())
        .split(',')
        .map(|s| s.trim().parse().unwrap())
        .collect();
    let ops: usize = std::env::var("SQL_COSTS_OPS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(2_000);
    let only = std::env::var("SQL_COSTS_ONLY").ok();
    let runs = |group: &str| {
        only.as_ref()
            .is_none_or(|o| o.split(',').any(|g| g == group))
    };
    println!(
        "== part five: {ROUNDS} rounds, a mean of {ops} calls a line; in rows walked (a row of \
         the table by `Tx::rows`, warm, the least of three walks); a block client cache of {} \
         MiB",
        crate::magoi::ClientConfig::default().cache_budget >> 20,
    );
    if runs("small") {
        small_five();
    }
    let sized = [
        "random", "search", "side", "crossing", "passes", "lookup", "hold",
    ];
    if !sized.iter().any(|group| runs(group)) {
        return;
    }
    for n in sizes {
        let (dir, magoi, db) = system_five(&n.to_string());
        let started = Instant::now();
        load_five(&db, n);
        println!();
        println!("== {n} rows, loaded in {:?}", started.elapsed());
        let c = db.begin().unwrap().table("c").unwrap().unwrap();
        let unit = {
            let tx = db.begin().unwrap();
            (0..3).map(|_| walk_whole(&tx, &c, n)).min().unwrap()
        };
        let fresh_walk = walk_whole(&fresh_five(&db, &c, "c_pkey"), &c, n);
        println!("   a row walked: {unit:?} (fresh, a walk of its own: {fresh_walk:?})");
        let mut lines = LinesFive::default();
        let mut seed = n;
        let mut below = |m: u64| {
            seed = mix(seed);
            seed % m
        };
        for round in 0..ROUNDS {
            round_five(&db, &c, n, (round, ops), &runs, &mut below, &mut lines);
        }
        println!(
            "   each line in rows walked a call (a crossing's: a row kept; a run's: its k rows):"
        );
        lines.print(unit);
        ratios_five(&lines, &runs);
        if runs("lookup") {
            lookups_five(&db, unit);
        }
        if runs("hold") {
            holding_five(&db, n, unit);
        }
        drop(db);
        drop(magoi);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ---------------------------------------------------------------------------------------
// The heuristics plan's measurement, part six (`docs/sql-heuristics-plan.md`, section 10,
// step 9): the choices, each statement run as chosen, as before the plan (every section
// off, at the factor of before, `WALK_FACTOR`), and each other way forced, at the factor of
// the table's length (`Factor::Measured`) but before's. Run by hand on the laptop server as
// the parts before are:
//
//     SQL_COSTS_DIR=<dir> cargo test --release -p db --lib sql_costs_part_six -- --ignored --nocapture
//
// `SQL_COSTS_ROWS` gives the sizes of parts two and three, the ordered reads and the outer
// table (default `100000,1000000`); `SQL_COSTS_USERS` the users of part four and of the
// merges (default `1000,100000`); `SQL_COSTS_ONLY` a list of the groups run (`two`,
// `three`, `four`, `ordered`, `outer`, `runs`), every one by default; `SQL_COSTS_CUTOFF` the
// seconds past which a way's first run is its only one (default 20).

/// One way of planning and running a statement in part six: its name, its choices, the
/// factor it runs at, and `EXPECTED_TIMES` in place of the plan's where given.
struct WaySix {
    name: String,
    choices: Choices,
    factor: exec::Factor,
    expected: Option<f64>,
}

impl WaySix {
    /// A way at the factor of the table's length.
    fn new(name: &str, choices: Choices) -> Self {
        WaySix {
            name: name.to_string(),
            choices,
            factor: exec::Factor::Measured,
            expected: None,
        }
    }

    /// As chosen.
    fn chosen() -> Self {
        WaySix::new("chosen", Choices::default())
    }

    /// As before the plan: every section off, at `WALK_FACTOR`.
    fn before() -> Self {
        WaySix {
            factor: exec::Factor::Fixed(WALK_FACTOR),
            ..WaySix::new(
                "before",
                Choices {
                    tuning: Some(Tuning::NONE),
                    ..Choices::default()
                },
            )
        }
    }

    /// As chosen, `section` taken out.
    fn without(name: &str, tuning: Tuning) -> Self {
        WaySix::new(
            name,
            Choices {
                tuning: Some(tuning),
                ..Choices::default()
            },
        )
    }
}

/// [`once`] of a way of part six: planned, timed from the plan to its last row, at its
/// factor and `EXPECTED_TIMES`.
fn once_six(db: &Db<LocalConnector>, text: &str, way: &WaySix) -> (Duration, usize, String) {
    let mut tx = db.begin().unwrap();
    let was = crate::sql::plan::order::EXPECTED_AT.with(|e| e.replace(way.expected));
    let prepared = sql::prepare(text).unwrap();
    let started = Instant::now();
    let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &way.choices)
        .unwrap_or_else(|e| panic!("{text}: {e:?}"));
    let reads = reads_of(&plan);
    let result =
        exec::run_with(&mut tx, plan, way.factor).unwrap_or_else(|e| panic!("{text}: {e:?}"));
    let took = started.elapsed();
    crate::sql::plan::order::EXPECTED_AT.with(|e| e.set(was));
    (took, result.len(), reads)
}

/// The cutoff of part six: a way whose first run passes it is run once.
fn cutoff_six() -> Duration {
    Duration::from_secs(
        std::env::var("SQL_COSTS_CUTOFF")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(20),
    )
}

/// Runs `text` each way of part six, `ROUNDS` rounds (one past the cutoff), and prints each
/// way's least and greatest time in rows walked of `unit` and over the fastest way's least,
/// its rows and its reads; then the numbers the chosen plan had, and whether the chosen
/// plan was the fastest.
fn measure_six(db: &Db<LocalConnector>, label: &str, text: &str, ways: &[WaySix], unit: Duration) {
    measure_six_within(db, label, text, ways, unit, 1.0);
}

/// [`measure_six`], a way not run whose plan's estimate, times `kept` (the share of its
/// correlated runs that answers kept by their values leave, as part four took it), passes
/// `SQL_COSTS_BUDGET` rows walked (default 3e9).
fn measure_six_within(
    db: &Db<LocalConnector>,
    label: &str,
    text: &str,
    ways: &[WaySix],
    unit: Duration,
    kept: f64,
) {
    println!();
    println!("-- {label}: {text}");
    let cutoff = cutoff_six();
    let budget: f64 = std::env::var("SQL_COSTS_BUDGET")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3e9);
    let mut results: Vec<(String, Duration, Duration, usize, String)> = Vec::new();
    let mut estimates: Vec<(String, f64)> = Vec::new();
    for way in ways {
        let estimated = {
            let tx = db.begin().unwrap();
            let explain = sql::prepare(&format!("EXPLAIN ESTIMATE {text}")).unwrap();
            let plan = sql::create_plan_with(&tx, &explain, &Params::new(), &way.choices).unwrap();
            crate::sql::plan::estimate::of(&plan.0).cost
        };
        estimates.push((way.name.clone(), estimated));
        if estimated * kept > budget {
            println!(
                "   {:<22} not run: estimated {estimated:.0} rows walked, past {budget:.0}",
                way.name
            );
            continue;
        }
        let mut times = Vec::new();
        let mut last = (0, String::new());
        for _ in 0..ROUNDS {
            let (took, rows, reads) = once_six(db, text, way);
            times.push(took);
            last = (rows, reads);
            if took > cutoff {
                break;
            }
        }
        let least = *times.iter().min().unwrap();
        let most = *times.iter().max().unwrap();
        results.push((way.name.clone(), least, most, last.0, last.1));
    }
    let Some(fastest) = results.iter().map(|r| r.1).min() else {
        return;
    };
    for (name, least, most, rows, reads) in &results {
        let walked = |d: &Duration| d.as_secs_f64() / unit.as_secs_f64();
        let estimate = (estimates.iter())
            .find(|(n, _)| n == name)
            .map_or(f64::NAN, |(_, e)| *e);
        println!(
            "   {name:<22} {:>12.0} - {:>12.0} rows walked  x{:<6.2} {rows:>8} rows  est \
             {estimate:>12.0}  {reads}",
            walked(least),
            walked(most),
            least.as_secs_f64() / fastest.as_secs_f64(),
        );
    }
    let tx = db.begin().unwrap();
    let prepared = sql::prepare(&format!("EXPLAIN ESTIMATE {text}")).unwrap();
    let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &ways[0].choices).unwrap();
    let numbers: Vec<String> = (plan.to_string().lines())
        .map(str::trim)
        .filter(|l| l.starts_with("estimate:") || l.starts_with("gives up after"))
        .map(str::to_string)
        .collect();
    println!("   numbers (chosen): {numbers:?}");
    if let Some(first) = results.iter().find(|r| r.0 == ways[0].name) {
        let chosen = first.1.as_secs_f64() / fastest.as_secs_f64();
        if chosen > 1.1 {
            println!("   NOT THE FASTEST: chosen x{chosen:.2}");
        }
    }
}

/// A system of the single shape in `SQL_COSTS_DIR`, named by `name`, and its partition's
/// `Db`.
fn system_six(name: &str) -> (std::path::PathBuf, Magoi, tables::Db<LocalConnector>) {
    let root = std::env::var("SQL_COSTS_DIR").map_or_else(|_| std::env::temp_dir(), Into::into);
    let dir = root.join(format!("sql-costs-six-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let config = LocalConfig {
        registry: crate::model::registry(),
        ..LocalConfig::single()
    };
    let magoi = Magoi::local(&dir, config).unwrap();
    magoi
        .create_partition("bench", tables::KIND, TreeCaps::DEFAULT)
        .unwrap();
    let partition = magoi.partition("bench").unwrap();
    let db = Db::new(&partition).unwrap();
    (dir, magoi, db)
}

/// A row walked of `table` in `db`, `n` rows: the best of three walks.
fn unit_six(db: &Db<LocalConnector>, table: &str, n: u64) -> Duration {
    let tx = db.begin().unwrap();
    let t = tx.table(table).unwrap().unwrap();
    let unit = (0..3)
        .map(|_| {
            let started = Instant::now();
            let walked = tx.rows(&t, 0).unwrap().count();
            assert_eq!(walked as u64, n);
            started.elapsed() / n as u32
        })
        .min()
        .unwrap();
    println!("   a row walked: {unit:?}");
    unit
}

/// `ANALYZE` of every table of `db`.
fn analyze_six(db: &Db<LocalConnector>) {
    let mut tx = db.begin().unwrap();
    sql::execute(&mut tx, &sql::prepare("ANALYZE").unwrap(), &Params::new()).unwrap();
    tx.commit().unwrap();
}

/// The ways of one table in part six: as chosen, before, by the rule, and as each of its
/// first four reads.
fn one_table_six() -> Vec<WaySix> {
    let mut ways = vec![
        WaySix::chosen(),
        WaySix::before(),
        WaySix::new(
            "rule",
            Choices {
                pick: Some(Pick::Rule),
                ..Choices::default()
            },
        ),
    ];
    for k in 0..4 {
        ways.push(WaySix::new(
            &format!("read {k}"),
            Choices {
                counts: Some(Counts::Never),
                pick: Some(Pick::Nth(k)),
                tuning: Some(Tuning::ALL),
                ..Choices::default()
            },
        ));
    }
    ways
}

/// The ways of a join of two tables in part six: as chosen, before, section 4 off (a row by
/// id and a lookup's row priced at 64 at every length), and in each order with its reads
/// chosen and with lookups.
fn two_tables_six() -> Vec<WaySix> {
    let mut ways = vec![
        WaySix::chosen(),
        WaySix::before(),
        WaySix::without(
            "section 4 off",
            Tuning {
                lengths: false,
                ..Tuning::ALL
            },
        ),
    ];
    for order in [[0, 1], [1, 0]] {
        for (reads, name) in [(Reads::Chosen, "chosen reads"), (Reads::Lookups, "lookups")] {
            ways.push(WaySix::new(
                &format!("{order:?} {name}"),
                Choices {
                    order: LoopOrder::Given(order.to_vec()),
                    reads,
                    counts: Some(Counts::Chosen),
                    pick: Some(Pick::Chosen),
                    tuning: Some(Tuning::ALL),
                    statistics: Some(crate::sql::plan::Analysed::Read),
                    ..Choices::default()
                },
            ));
        }
    }
    ways
}

/// The ways of a correlated subquery in part six: as chosen, before, made a join, and run
/// for each row.
fn subquery_six() -> Vec<WaySix> {
    use crate::sql::plan::Weigh;
    vec![
        WaySix::chosen(),
        WaySix::before(),
        WaySix::without(
            "section 8 off",
            Tuning {
                subjoins: false,
                ..Tuning::ALL
            },
        ),
        WaySix::new(
            "set (Always)",
            Choices {
                weigh: Some(Weigh::Always),
                ..Choices::default()
            },
        ),
        WaySix::new(
            "runs (Never)",
            Choices {
                weigh: Some(Weigh::Never),
                ..Choices::default()
            },
        ),
    ]
}

/// Part two's statements in part six: one table, its order, joins, around the counted
/// lengths, the sets and a correlated `EXISTS`, on `load`'s tables of `n` rows.
fn two_six(n: u64) {
    let (dir, magoi, db) = system_six(&format!("two-{n}"));
    let started = Instant::now();
    load(&db, n);
    println!();
    println!(
        "== part two's tables, {n} rows, loaded in {:?}",
        started.elapsed()
    );
    let unit = unit_six(&db, "c", n);
    let half = n / 2;
    let one: Vec<(String, String)> = vec![
        ("1a".into(), "SELECT id FROM c WHERE p = 3 AND q = 7".into()),
        (
            "1b".into(),
            "SELECT id FROM c WHERE p IN (1, 2, 3) AND q < 10".into(),
        ),
        (
            "1c".into(),
            "SELECT id FROM c WHERE p IN (1, 2, 3) AND q < 100".into(),
        ),
        (
            "1d".into(),
            "SELECT id FROM c WHERE p IN (1, 2, 3) AND q < 500".into(),
        ),
        (
            "2a, spread".into(),
            "SELECT id FROM c WHERE p = 3 ORDER BY w LIMIT 10".into(),
        ),
        (
            "2b, the far end".into(),
            "SELECT id FROM c WHERE z = 1 ORDER BY w LIMIT 10".into(),
        ),
        (
            "2c, the near end".into(),
            "SELECT id FROM c WHERE z = 1 ORDER BY w DESC LIMIT 10".into(),
        ),
    ];
    for (label, text) in one {
        measure_six(&db, &label, &text, &one_table_six(), unit);
    }
    for (label, text) in [
        (
            "3a, narrow",
            "SELECT count(*) FROM c JOIN e ON e.k = c.w WHERE c.w < 1000".to_string(),
        ),
        (
            "3b, wide",
            format!("SELECT count(*) FROM c JOIN e ON e.k = c.w WHERE c.w < {half}"),
        ),
    ] {
        measure_six(&db, label, &text, &two_tables_six(), unit);
    }
    for table in ["s999", "s1000"] {
        let text = format!("SELECT id FROM {table} WHERE p = 3 AND q = 7");
        measure_six(&db, &format!("4, {table}"), &text, &one_table_six(), unit);
    }
    for m in SMALL {
        let text = format!("SELECT id FROM ta{m} WHERE p = 3 AND q = 7");
        measure_six(&db, &format!("4c, ta{m}"), &text, &one_table_six(), unit);
        let text = format!("SELECT id FROM tb{m} WHERE p = 3 AND s = '{}'", letters(13));
        measure_six(&db, &format!("4d, tb{m}, s"), &text, &one_table_six(), unit);
        let text = format!("SELECT id FROM tb{m} WHERE p = 3 AND q < 5 AND s > 'm'");
        measure_six(
            &db,
            &format!("4e, tb{m}, the rule right"),
            &text,
            &one_table_six(),
            unit,
        );
    }
    for (label, set) in [
        ("5a, below the edge", format!("g = 7 AND v < {half}")),
        ("5b, at the edge", "g = 7".to_string()),
        ("5c, above the edge", "g IN (7, 8)".to_string()),
    ] {
        let text = format!(
            "SELECT count(*) FROM c JOIN e ON e.k = c.w WHERE c.w IN (SELECT v FROM h WHERE {set})"
        );
        measure_six(&db, label, &text, &two_tables_six(), unit);
    }
    let text = "SELECT count(*) FROM c JOIN e ON e.k = c.w WHERE c.p = 3 AND EXISTS \
                (SELECT 1 FROM f WHERE f.k = e.k)";
    measure_six(&db, "6, a correlated EXISTS", text, &two_tables_six(), unit);
    drop(db);
    drop(magoi);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Part three's joins in part six, every table analysed: as chosen, before, and each order
/// and read.
fn three_six(n: u64) {
    let (dir, magoi, db) = system_six(&format!("three-{n}"));
    let started = Instant::now();
    load_three(&db, n);
    println!();
    println!(
        "== part three's tables, {n} rows, loaded in {:?}",
        started.elapsed()
    );
    let unit = unit_six(&db, "c", n);
    analyze_six(&db);
    let joins = [
        (
            "7a",
            "SELECT count(*) FROM rates r JOIN orders o ON o.status = r.k".to_string(),
        ),
        (
            "7b",
            "SELECT count(*) FROM rates r JOIN orders o ON o.status = r.k WHERE r.v = 2"
                .to_string(),
        ),
        (
            "7c",
            "SELECT count(*) FROM users u JOIN orders o ON o.user_id = u.id WHERE u.g = 7"
                .to_string(),
        ),
        (
            "7d",
            format!(
                "SELECT count(*) FROM users u JOIN orders o ON o.user_id = u.id WHERE u.id < {}",
                n / 30
            ),
        ),
        (
            "7e",
            "SELECT count(*) FROM kinds k JOIN orders o ON o.skew = k.k".to_string(),
        ),
        (
            "7f",
            "SELECT count(*) FROM kinds k JOIN orders o ON o.skew = k.k WHERE k.v = 0".to_string(),
        ),
        (
            "7g",
            "SELECT count(*) FROM kinds k JOIN orders o ON o.skew = k.k WHERE k.v = 3".to_string(),
        ),
    ];
    for (label, text) in joins {
        let mut ways = two_tables_six();
        ways.insert(
            2,
            WaySix::without(
                "section 7 off",
                Tuning {
                    holds: false,
                    ..Tuning::ALL
                },
            ),
        );
        measure_six(&db, label, &text, &ways, unit);
    }
    drop(db);
    drop(magoi);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Part four's statements in part six, every table analysed, `oi` with an index on `v`
/// besides: as chosen, before, section 8 off, made a join and run for each row; a way whose
/// first run passes the cutoff run once, and the runs of a statement that held a set of `n`
/// values tried for each of `n` rows past 100,000 rows not run.
fn four_six(n: u64, ratio: u64) {
    let (dir, magoi, db) = system_six(&format!("four-{n}-{ratio}"));
    let started = Instant::now();
    load_four(&db, n, ratio);
    let mut tx = db.begin().unwrap();
    let oi = tx.table("oi").unwrap().unwrap();
    tx.create_index(&oi, &Index::new("oi_v", &["v"])).unwrap();
    tx.commit().unwrap();
    analyze_six(&db);
    println!();
    println!(
        "== part four's tables, u of {n} rows, o and oi of {} rows, loaded and analysed in {:?}",
        n * ratio,
        started.elapsed()
    );
    let unit = unit_six(&db, "o", n * ratio);
    let only = std::env::var("SQL_COSTS_FORMS").ok();
    for (label, text) in statements_four() {
        if only.as_ref().is_some_and(|o| !label.contains(o.as_str())) {
            continue;
        }
        let held = n >= 100_000
            && label.contains("many values")
            && !label.contains("one outer row")
            && (label.starts_with("NOT EXISTS")
                || (!label.contains("LIMIT")
                    && (label.starts_with("NOT IN") || label.starts_with("count"))));
        let mut ways = subquery_six();
        if held {
            ways.retain(|w| w.name == "chosen" || w.name.starts_with("runs"));
        }
        // The runs a kept answer saves: with few values, ten keys, not a run a row.
        let kept = match label.contains("few values") && !label.contains("one outer") {
            true => 10.0 / n as f64,
            false => 1.0,
        };
        measure_six_within(&db, &label, &text, &ways, unit, kept);
    }
    drop(db);
    drop(magoi);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The ordered reads (section 6): `m` of `n` rows, `w` the id, `far` 1 in the last tenth
/// of the ids, `mid` 1 in the middle tenth, `spread` 1 in every tenth row, an index on each;
/// each read in `w`'s order with its kept rows at the far end, in the middle and spread, as
/// chosen at `EXPECTED_TIMES` 2, 4 and 8, before, with section 6 off, and each read forced;
/// and an ordered read near the break-even, its alternative within 1.5 times its expected
/// cost, its kept rows spread, which the margin turns away.
fn ordered_six(n: u64) {
    let (dir, magoi, db) = system_six(&format!("ordered-{n}"));
    let started = Instant::now();
    let mut tx = db.begin().unwrap();
    let columns = [
        int("id"),
        int("w"),
        int("far"),
        int("mid"),
        int("spread"),
        int("r"),
        int("rfar"),
    ];
    let indexes = [
        Index::primary("m_pkey", &["id"]),
        Index::new("m_w", &["w"]),
        Index::new("m_far", &["far"]),
        Index::new("m_mid", &["mid"]),
        Index::new("m_spread", &["spread"]),
        Index::new("m_r", &["r"]),
        Index::new("m_rfar", &["rfar"]),
    ];
    // `r` a shuffle of the ids (7,919 is prime, so `i * 7919 % n` takes each value once),
    // so that a read in `r`'s order reads its rows at random; `rfar` 1 in the last tenth
    // of `r`'s order.
    let shuffled = |i: u64| i * 7_919 % n;
    let rows = (1..=n).map(|i| {
        [
            i,
            i,
            u64::from(i > n - n / 10),
            u64::from(i > n * 9 / 20 && i <= n * 11 / 20),
            u64::from(i % 10 == 0),
            shuffled(i),
            u64::from(shuffled(i) >= n - n / 10),
        ]
        .map(|v| Value::Integer(v as i64))
        .to_vec()
    });
    let def = TableDef {
        name: "m",
        columns: &columns,
        indexes: &indexes,
    };
    tx.load_table(&def, rows).unwrap();
    tx.commit().unwrap();
    println!();
    println!("== m of {n} rows, loaded in {:?}", started.elapsed());
    let unit = unit_six(&db, "m", n);
    let ways = || {
        let mut ways = Vec::new();
        for times in [4.0, 2.0, 8.0] {
            let mut way = WaySix::chosen();
            way.name = format!("chosen at {times}");
            way.expected = Some(times);
            ways.push(way);
        }
        ways.push(WaySix::before());
        ways.push(WaySix::without(
            "section 6 off",
            Tuning {
                ordered: false,
                ..Tuning::ALL
            },
        ));
        for k in 0..2 {
            ways.push(WaySix::new(
                &format!("read {k}"),
                Choices {
                    counts: Some(Counts::Never),
                    pick: Some(Pick::Nth(k)),
                    tuning: Some(Tuning::ALL),
                    ..Choices::default()
                },
            ));
        }
        ways
    };
    for (label, column) in [
        ("the far end", "far"),
        ("the middle", "mid"),
        ("spread", "spread"),
    ] {
        let text = format!("SELECT id FROM m WHERE {column} = 1 ORDER BY w LIMIT 10");
        measure_six(&db, &format!("2b's shape, {label}"), &text, &ways(), unit);
    }
    // Near the break-even: the read in order expected to read `k / 0.1` rows by id, within
    // 1.5 times the sort's cost of about a walk of the table.
    let k = n / 800;
    let text = format!("SELECT id FROM m WHERE spread = 1 ORDER BY w LIMIT {k}");
    measure_six(&db, "near the break-even, spread", &text, &ways(), unit);
    // The same read in `r`'s order, whose rows lie at random in the table, not in id order.
    for (label, text) in [
        (
            "2b's shape in a shuffled order, the far end",
            "SELECT id FROM m WHERE rfar = 1 ORDER BY r LIMIT 10".to_string(),
        ),
        (
            "2b's shape in a shuffled order, spread",
            "SELECT id FROM m WHERE spread = 1 ORDER BY r LIMIT 10".to_string(),
        ),
        (
            "near the break-even in a shuffled order, spread",
            format!("SELECT id FROM m WHERE spread = 1 ORDER BY r LIMIT {k}"),
        ),
    ] {
        measure_six(&db, label, &text, &ways(), unit);
    }
    drop(db);
    drop(magoi);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Section 8 (b)'s outer table: `b` of `n` rows, `c500`, `c2000`, `c5000` and `c50000` of 500,
/// 2,000 (more than the answers kept, fewer than `MANY_VALUES`), 5,000 and 50,000 values, an
/// index on each; `t` of 2,000 rows, `k` of 50,000 values, `v` of 3, no index on `k`. Each
/// `EXISTS` and `NOT EXISTS` of `t` correlated on one of `b`'s columns, analysed: as chosen,
/// made a join, and run for each row (before the plan and with section 8 off the same plan).
fn outer_six(n: u64) {
    let (dir, magoi, db) = system_six(&format!("outer-{n}"));
    let started = Instant::now();
    let mut tx = db.begin().unwrap();
    let columns = [
        int("id"),
        int("c500"),
        int("c2000"),
        int("c5000"),
        int("c50000"),
    ];
    let indexes = [
        Index::primary("b_pkey", &["id"]),
        Index::new("b_c500", &["c500"]),
        Index::new("b_c2000", &["c2000"]),
        Index::new("b_c5000", &["c5000"]),
        Index::new("b_c50000", &["c50000"]),
    ];
    let rows = (1..=n).map(|i| {
        [
            i,
            mix(i) % 500,
            mix(i) % 2_000,
            mix(i) % 5_000,
            mix(i) % 50_000,
        ]
        .map(|v| Value::Integer(v as i64))
        .to_vec()
    });
    let def = TableDef {
        name: "b",
        columns: &columns,
        indexes: &indexes,
    };
    tx.load_table(&def, rows).unwrap();
    // `t` of 2,000 rows, so that the runs of a column of more values than are kept, one a
    // row of `b`, can be timed.
    let columns = [int("id"), int("k"), int("v")];
    let indexes = [Index::primary("t_pkey", &["id"])];
    let rows = (1..=2_000).map(|i| {
        [i, mix(i + 7) % 50_000, i % 3]
            .map(|v| Value::Integer(v as i64))
            .to_vec()
    });
    let def = TableDef {
        name: "t",
        columns: &columns,
        indexes: &indexes,
    };
    tx.load_table(&def, rows).unwrap();
    tx.commit().unwrap();
    analyze_six(&db);
    println!();
    println!(
        "== b and t of {n} rows, loaded and analysed in {:?}",
        started.elapsed()
    );
    let unit = unit_six(&db, "b", n);
    // Before the plan, with section 8 off and run for each row are one plan here: the runs.
    let ways = || {
        let mut ways = subquery_six();
        ways.retain(|w| {
            w.name == "chosen" || w.name.starts_with("set") || w.name.starts_with("runs")
        });
        ways
    };
    for column in ["c500", "c2000", "c5000", "c50000"] {
        for form in ["EXISTS", "NOT EXISTS"] {
            let text = format!(
                "SELECT count(*) FROM b WHERE {form} (SELECT 1 FROM t WHERE t.k = b.{column} \
                 AND t.v = 1)"
            );
            // The runs a kept answer saves: 500 keys, within the answers kept; past them
            // a run a row.
            let kept = match column {
                "c500" => 500.0 / n as f64,
                _ => 1.0,
            };
            measure_six_within(
                &db,
                &format!("8b, {form}, {column}"),
                &text,
                &ways(),
                unit,
                kept,
            );
        }
    }
    drop(db);
    drop(magoi);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Section 9's shapes: `users` of `n` rows (`g` of `n / 10` values), and `orders` and
/// `orders_s` of `3 n` rows (`user_id` 3 orders a user, `status` of 5 values), `orders` an
/// index on `user_id` then one on `status`, `orders_s` the two the other way, so that a made
/// read's pick takes `status` first. The plain case (a key's `EXISTS`), one outer row, a
/// `LIMIT` with no sort key, and outer columns no key, each through a subquery in `FROM` of
/// the open orders: as chosen, before, and with section 9 off.
fn runs_six(n: u64) {
    let (dir, magoi, db) = system_six(&format!("runs-{n}"));
    let started = Instant::now();
    let mut tx = db.begin().unwrap();
    let columns = [int("id"), int("g")];
    let indexes = [Index::primary("users_pkey", &["id"])];
    let rows = (1..=n).map(|i| {
        [i, i % (n / 10).max(1)]
            .map(|v| Value::Integer(v as i64))
            .to_vec()
    });
    let def = TableDef {
        name: "users",
        columns: &columns,
        indexes: &indexes,
    };
    tx.load_table(&def, rows).unwrap();
    for (name, first, second) in [
        ("orders", "user_id", "status"),
        ("orders_s", "status", "user_id"),
    ] {
        let columns = [int("id"), int("user_id"), int("status")];
        let indexes = [
            Index::primary(format!("{name}_pkey"), &["id"]),
            Index::new(format!("{name}_{first}"), &[first]),
            Index::new(format!("{name}_{second}"), &[second]),
        ];
        let rows = (1..=3 * n).map(|i| {
            [i, mix(i) % n + 1, i % 5]
                .map(|v| Value::Integer(v as i64))
                .to_vec()
        });
        let def = TableDef {
            name,
            columns: &columns,
            indexes: &indexes,
        };
        tx.load_table(&def, rows).unwrap();
    }
    tx.commit().unwrap();
    println!();
    println!(
        "== users of {n} rows, orders of {}, loaded in {:?}",
        3 * n,
        started.elapsed()
    );
    let unit = unit_six(&db, "orders", 3 * n);
    let ways = || {
        vec![
            WaySix::chosen(),
            WaySix::before(),
            WaySix::without(
                "section 9 off",
                Tuning {
                    runs: false,
                    ..Tuning::ALL
                },
            ),
        ]
    };
    for table in ["orders", "orders_s"] {
        let open = format!("(SELECT * FROM {table} WHERE status = 1) o");
        for (label, text) in [
            (
                "the plain case",
                format!(
                    "SELECT count(*) FROM users u WHERE EXISTS (SELECT 1 FROM {open} WHERE o.user_id = u.id)"
                ),
            ),
            (
                "one outer row",
                format!(
                    "SELECT count(*) FROM users u WHERE u.id = 7 AND EXISTS (SELECT 1 FROM {open} WHERE o.user_id = u.id)"
                ),
            ),
            (
                "a LIMIT with no sort key",
                format!(
                    "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM {open} WHERE o.user_id = u.id) LIMIT 10"
                ),
            ),
            (
                "outer columns no key",
                format!(
                    "SELECT count(*) FROM users u WHERE EXISTS (SELECT 1 FROM {open} WHERE o.user_id = u.g)"
                ),
            ),
        ] {
            measure_six(&db, &format!("9, {label}, {table}"), &text, &ways(), unit);
        }
    }
    drop(db);
    drop(magoi);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "a measurement, run by hand: docs/sql-heuristics-plan.md, section 10, step 9"]
fn sql_costs_part_six() {
    let list = |name: &str, default: &str| -> Vec<u64> {
        std::env::var(name)
            .unwrap_or_else(|_| default.to_string())
            .split(',')
            .map(|s| s.trim().parse().unwrap())
            .collect()
    };
    let sizes = list("SQL_COSTS_ROWS", "100000,1000000");
    let users = list("SQL_COSTS_USERS", "1000,100000");
    let only = std::env::var("SQL_COSTS_ONLY").ok();
    let runs = |group: &str| {
        only.as_ref()
            .is_none_or(|o| o.split(',').any(|g| g == group))
    };
    for &n in &sizes {
        if runs("ordered") {
            ordered_six(n);
        }
        if runs("two") {
            two_six(n);
        }
        if runs("three") {
            three_six(n);
        }
        if runs("outer") {
            outer_six(n);
        }
    }
    for &n in &users {
        if runs("runs") {
            runs_six(n);
        }
        if runs("four") {
            for ratio in [10, 100] {
                if n * ratio <= 10_000_000 {
                    four_six(n, ratio);
                }
            }
        }
    }
}

/// Part seven's ways of a statement (`docs/sql-ordered-reads-plan.md`, section 18): as chosen,
/// with each section and heuristic named in `off` taken out, and with the read in order forced
/// (the margin off).
fn ways_seven(off: &[(&str, InOrder)]) -> Vec<WaySix> {
    let mut ways = vec![WaySix::chosen()];
    for (name, in_order) in off {
        ways.push(WaySix::new(
            name,
            Choices {
                in_order: Some(*in_order),
                ..Choices::default()
            },
        ));
    }
    ways.push(WaySix::new(
        "forced",
        Choices {
            in_order: Some(InOrder {
                margin: false,
                ..InOrder::ALL
            }),
            ..Choices::default()
        },
    ));
    ways.push(WaySix::new(
        "plan off",
        Choices {
            in_order: Some(InOrder::NONE),
            ..Choices::default()
        },
    ));
    ways
}

/// `InOrder::ALL` with `change` made.
fn all_but(change: impl FnOnce(&mut InOrder)) -> InOrder {
    let mut in_order = InOrder::ALL;
    change(&mut in_order);
    in_order
}

/// Part seven's tables at `n` orders (`docs/sql-ordered-reads-plan.md`, section 18, A):
/// `users` of `n / 100` rows (`city` of 50 values, `d10` 1 in 10); `orders` of `n`, 100 a user
/// spread over the table (`user_id` the id modulo the users), `at` the id, `far` 1 for the last
/// hundredth of the users' orders, `d10` and `d1000` 0 one time in 10 and in 1,000, an index on
/// `(user_id, at)`, on `at`, and on each of `far`, `d10` and `d1000`, so that their shares are
/// counted or analysed and only their place in the order is against the read; `runs` of `n`, `r10` in runs of 10 and `r10k` of 10,000, an
/// index on each, `x` a shuffle; `made` of `n`, `g10` and `g1000` of 10 and 1,000 rows a
/// value, an index on `(g10, at)` and on `(g1000, at)`, `d1000` as `orders`'.
fn load_seven(db: &Db<LocalConnector>, n: u64) {
    let users = (n / 100).max(1);
    let mut tx = db.begin().unwrap();
    let def = |name, columns: &[Column], indexes: &[Index]| -> (String, Vec<Column>, Vec<Index>) {
        let _: &str = name;
        (name.to_string(), columns.to_vec(), indexes.to_vec())
    };
    let shuffled = |i: u64| i * 7_919 % n;
    let tables = [
        (
            def(
                "users",
                &[int("id"), int("city"), int("d10")],
                &[Index::primary("users_pkey", &["id"])],
            ),
            (1..=users)
                .map(|i| vec![i, i % 50, u64::from(i % 10 == 0)])
                .collect::<Vec<_>>(),
        ),
        (
            def(
                "orders",
                &[
                    int("id"),
                    int("user_id"),
                    int("at"),
                    int("far"),
                    int("d10"),
                    int("d1000"),
                ],
                &[
                    Index::primary("orders_pkey", &["id"]),
                    Index::new("orders_user", &["user_id", "at"]),
                    Index::new("orders_at", &["at"]),
                    Index::new("orders_far", &["far"]),
                    Index::new("orders_d10", &["d10"]),
                    Index::new("orders_d1000", &["d1000"]),
                ],
            ),
            (1..=n)
                .map(|i| {
                    let user = i % users + 1;
                    vec![
                        i,
                        user,
                        i,
                        u64::from(user > users - users / 100),
                        u64::from(i % 10 != 0),
                        u64::from(i % 1_000 != 0),
                    ]
                })
                .collect(),
        ),
        (
            def(
                "runs",
                &[int("id"), int("r10"), int("r10k"), int("x")],
                &[
                    Index::primary("runs_pkey", &["id"]),
                    Index::new("runs_r10", &["r10"]),
                    Index::new("runs_r10k", &["r10k"]),
                ],
            ),
            (1..=n)
                .map(|i| vec![i, i / 10, i / 10_000, shuffled(i)])
                .collect(),
        ),
        (
            def(
                "made",
                &[int("id"), int("g10"), int("g1000"), int("at"), int("d1000")],
                &[
                    Index::primary("made_pkey", &["id"]),
                    Index::new("made_g10", &["g10", "at"]),
                    Index::new("made_g1000", &["g1000", "at"]),
                ],
            ),
            (1..=n)
                .map(|i| {
                    vec![
                        i,
                        i % (n / 10),
                        i % (n / 1_000).max(1),
                        i,
                        u64::from(i % 1_000 != 0),
                    ]
                })
                .collect(),
        ),
    ];
    for ((name, columns, indexes), rows) in tables {
        let def = TableDef {
            name: &name,
            columns: &columns,
            indexes: &indexes,
        };
        let rows = rows
            .into_iter()
            .map(|r| r.into_iter().map(|v| Value::Integer(v as i64)).collect());
        tx.load_table(&def, rows).unwrap();
    }
    tx.commit().unwrap();
}

/// Part seven, A (`docs/sql-ordered-reads-plan.md`, section 18), at `n` orders, its tables
/// analysed where `analysed`: each statement as chosen, with its section or heuristic off,
/// forced, and with the plan off.
fn seven_a(n: u64, analysed: bool) {
    let label = if analysed { "analysed" } else { "not analysed" };
    let (dir, magoi, db) = system_six(&format!("seven-{n}-{label}"));
    let started = Instant::now();
    load_seven(&db, n);
    if analysed {
        analyze_six(&db);
    }
    println!();
    println!(
        "== part seven, A, {n} orders, {label}, loaded in {:?}",
        started.elapsed()
    );
    let unit = unit_six(&db, "orders", n);
    let joins = || {
        ways_seven(&[(
            "joins off",
            all_but(|o| {
                o.joins = false;
            }),
        )])
    };
    // A join with keys on the first table: near the start of the order, at three windows.
    for limit in [1, 10, 1_000] {
        let text = format!(
            "SELECT u.id, o.at FROM users u JOIN orders o ON o.user_id = u.id \
             ORDER BY u.id LIMIT {limit}"
        );
        measure_six(
            &db,
            &format!("join, near, LIMIT {limit}"),
            &text,
            &joins(),
            unit,
        );
    }
    // The far end: the users whose orders the `WHERE` keeps come last in the order.
    let text = "SELECT u.id, o.at FROM users u JOIN orders o ON o.user_id = u.id \
                WHERE o.far = 1 ORDER BY u.id LIMIT 10";
    measure_six(&db, "join, the far end", text, &joins(), unit);
    // A `WHERE` on the other table keeping 1 in 10 and 1 in 1,000.
    for column in ["d10", "d1000"] {
        let text = format!(
            "SELECT u.id, o.at FROM users u JOIN orders o ON o.user_id = u.id \
             WHERE o.{column} = 0 ORDER BY u.id LIMIT 10"
        );
        measure_six(&db, &format!("join, {column}"), &text, &joins(), unit);
    }
    // A conjunct that holds a subquery, near and at the far end: the same loops sorted as
    // the fallback, and with the heuristic off, sorted.
    let same = || {
        ways_seven(&[(
            "same loops off",
            all_but(|o| {
                o.same_loops = false;
            }),
        )])
    };
    for (where_, label) in [("", "near"), ("o.far = 1 AND ", "the far end")] {
        let text = format!(
            "SELECT u.id, o.at FROM users u JOIN orders o ON o.user_id = u.id \
             WHERE {where_}(SELECT count(*) FROM users v WHERE v.id = o.user_id \
             AND v.d10 = u.d10) > 0 ORDER BY u.id LIMIT 10"
        );
        measure_six(
            &db,
            &format!("join with a subquery, {label}"),
            &text,
            &same(),
            unit,
        );
    }
    // An index that holds the first keys: runs of 10 and of 10,000 (the guess right and
    // wrong where not analysed).
    let runs = || {
        ways_seven(&[
            (
                "runs off",
                all_but(|o| {
                    o.runs = false;
                }),
            ),
            (
                "guesses off",
                all_but(|o| {
                    o.guesses = false;
                }),
            ),
        ])
    };
    for column in ["r10", "r10k"] {
        let text = format!("SELECT id FROM runs ORDER BY {column}, x LIMIT 10");
        measure_six(&db, &format!("first keys, {column}"), &text, &runs(), unit);
    }
    // A made read under a captured value, 10 and 1,000 rows a value, its filter keeping
    // every row and one in a thousand.
    let made = || {
        ways_seven(&[
            (
                "made off",
                all_but(|o| {
                    o.made = false;
                }),
            ),
            (
                "weighing off",
                all_but(|o| {
                    o.made_weighed = false;
                }),
            ),
        ])
    };
    for column in ["g10", "g1000"] {
        for filter in ["", " AND m.d1000 = 0"] {
            let text = format!(
                "SELECT u.id, (SELECT m.at FROM made m WHERE m.{column} = u.id{filter} \
                 ORDER BY m.at DESC LIMIT 1) FROM users u WHERE u.id <= 100"
            );
            let label = format!(
                "made read, {column}{}",
                if filter.is_empty() { "" } else { ", filtered" }
            );
            measure_six(&db, &label, &text, &made(), unit);
        }
    }
    // The carry-on at the far end: the rule's read in `at`'s order (the heuristics plan's
    // margin off) giving up at `n / factor` rows, carried on and starting again.
    let carried = |carried: bool| {
        WaySix::new(
            if carried { "carried" } else { "started again" },
            Choices {
                tuning: Some(Tuning {
                    ordered: false,
                    ..Tuning::ALL
                }),
                in_order: Some(all_but(|o| o.carried = carried)),
                ..Choices::default()
            },
        )
    };
    let text = "SELECT id FROM orders WHERE far = 1 AND at > 0 ORDER BY at LIMIT 10";
    let ways = [WaySix::chosen(), carried(true), carried(false)];
    measure_six(&db, "the carry-on, the far end", text, &ways, unit);
    drop(db);
    drop(magoi);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A table of part seven, B: its name, columns and indexes, and its rows.
type TableSeven = (String, Vec<Column>, Vec<Index>, Vec<Vec<u64>>);

/// Part seven's tables for B at `n` rows (`docs/sql-ordered-reads-plan.md`, section 18, B):
/// `lines` of `n`, `k1`, `k10`, `k100` and `k1000` each a key of that many rows spread over
/// the table, `at` a shuffle of the ids (so that a key's rows in `at`'s order are not in id
/// order), `v` the id modulo 1,000, an index on each key with `at` and one on `at`; `c1` to
/// `c1000`, a key's table, `n` over its rows, `code` a shuffle of the ids, NOT NULL and
/// unique; `grouped` of `n`, `g1`, `g100` and `g10k` of groups of 1, 100 and 10,000 rows side
/// by side, `g100s` and `g10ks` the same sizes spread over the table, an index on each;
/// `outer_t` of `n / 10`, `s` and `u` shuffles of the ids, an index on `s` alone, `k` of two
/// rows a value (no key, `n / 20` values), `v` of 10 values; `inner_t` of `n / 10`, `r` and
/// `q` the outer ids spread, an index on `r` alone, `w` of 10 values.
fn load_seven_b(db: &Db<LocalConnector>, n: u64) {
    let mut tx = db.begin().unwrap();
    let small = (n / 10).max(1);
    let shuffle = |i: u64, m: u64| i * 7_919 % m + 1;
    let mut tables: Vec<TableSeven> = Vec::new();
    tables.push((
        "lines".to_string(),
        ["id", "k1", "k10", "k100", "k1000", "at", "v"]
            .map(int)
            .to_vec(),
        vec![
            Index::primary("lines_pkey", &["id"]),
            Index::new("lines_k1", &["k1", "at"]),
            Index::new("lines_k10", &["k10", "at"]),
            Index::new("lines_k100", &["k100", "at"]),
            Index::new("lines_k1000", &["k1000", "at"]),
            Index::new("lines_at", &["at"]),
        ],
        (1..=n)
            .map(|i| {
                let key = |per: u64| i % (n / per).max(1) + 1;
                vec![
                    i,
                    key(1),
                    key(10),
                    key(100),
                    key(1_000),
                    shuffle(i, n),
                    i % 1_000,
                ]
            })
            .collect(),
    ));
    for per in [1, 10, 100, 1_000] {
        let keys = (n / per).max(1);
        let name = format!("c{per}");
        tables.push((
            name.clone(),
            vec![int("id"), int("code")],
            vec![
                Index::primary(format!("{name}_pkey"), &["id"]),
                Index::new(format!("{name}_code"), &["code"]).unique(),
            ],
            (1..=keys).map(|i| vec![i, shuffle(i, keys)]).collect(),
        ));
    }
    tables.push((
        "grouped".to_string(),
        ["id", "g1", "g100", "g10k", "g100s", "g10ks", "v"]
            .map(int)
            .to_vec(),
        vec![
            Index::primary("grouped_pkey", &["id"]),
            Index::new("grouped_g1", &["g1"]),
            Index::new("grouped_g100", &["g100"]),
            Index::new("grouped_g10k", &["g10k"]),
            Index::new("grouped_g100s", &["g100s"]),
            Index::new("grouped_g10ks", &["g10ks"]),
        ],
        (1..=n)
            .map(|i| {
                let spread = |per: u64| i % (n / per).max(1);
                vec![
                    i,
                    i,
                    i / 100,
                    i / 10_000,
                    spread(100),
                    spread(10_000),
                    i % 97,
                ]
            })
            .collect(),
    ));
    tables.push((
        "outer_t".to_string(),
        ["id", "s", "u", "k", "v"].map(int).to_vec(),
        vec![
            Index::primary("outer_t_pkey", &["id"]),
            Index::new("outer_t_s", &["s"]),
        ],
        (1..=small)
            .map(|i| {
                let u = (i * 104_729) % small + 1;
                vec![i, shuffle(i, small), u, i / 2 + 1, i % 10]
            })
            .collect(),
    ));
    tables.push((
        "inner_t".to_string(),
        ["id", "r", "q", "w"].map(int).to_vec(),
        vec![
            Index::primary("inner_t_pkey", &["id"]),
            Index::new("inner_t_r", &["r"]),
        ],
        (1..=small)
            .map(|i| {
                let outer = shuffle(i, small);
                vec![i, outer, outer, i % 10]
            })
            .collect(),
    ));
    for (name, columns, indexes, rows) in tables {
        let def = TableDef {
            name: &name,
            columns: &columns,
            indexes: &indexes,
        };
        let rows = rows
            .into_iter()
            .map(|r| r.into_iter().map(|v| Value::Integer(v as i64)).collect());
        tx.load_table(&def, rows).unwrap();
    }
    tx.commit().unwrap();
}

/// Part seven, B (`docs/sql-ordered-reads-plan.md`, section 18), at `n` rows, its tables
/// analysed where `analysed`, the groups `runs` names (`chains`, `arms`, `groups`, `rule14`):
/// each statement as chosen, with its section or heuristic off, forced, and with the plan
/// off.
fn seven_b(n: u64, analysed: bool, runs: &dyn Fn(&str) -> bool) {
    let label = if analysed { "analysed" } else { "not analysed" };
    let (dir, magoi, db) = system_six(&format!("seven-b-{n}-{label}"));
    let started = Instant::now();
    load_seven_b(&db, n);
    if analysed {
        analyze_six(&db);
    }
    println!();
    println!(
        "== part seven, B, {n} rows, {label}, loaded in {:?}",
        started.elapsed()
    );
    let unit = unit_six(&db, "lines", n);
    // A lookup in its index's order against the same lookup sorted: a chain past a unique
    // key, 1, 10, 100 and 1,000 rows an outer row (`OUT_OF_ORDER`), a window of 10,000 rows,
    // whole outer rows, so that both read the same rows; the lookups sorted forced (the
    // chain off, the margin off: the first key held, each run sorted).
    if runs("chains") {
        let chains = || {
            ways_seven(&[
                ("chains off", all_but(|o| o.chains = false)),
                ("out of order off", all_but(|o| o.out_of_order = false)),
                (
                    "lookups sorted, forced",
                    all_but(|o| {
                        o.chains = false;
                        o.margin = false;
                    }),
                ),
            ])
        };
        for per in [1, 10, 100, 1_000] {
            let text = format!(
                "SELECT c.code, l.at FROM c{per} c JOIN lines l ON l.k{per} = c.id \
                 ORDER BY c.code, l.at LIMIT 10000"
            );
            measure_six(&db, &format!("chain, {per} a row"), &text, &chains(), unit);
        }
    }
    // A compound of two and of eight arms, the tail carried into each.
    if runs("arms") {
        let arms = || ways_seven(&[("arms off", all_but(|o| o.arms = false))]);
        for count in [2, 8] {
            let text = (0..count)
                .map(|j| format!("SELECT at AS k FROM lines WHERE mod(v, {count}) = {j}"))
                .collect::<Vec<_>>()
                .join(" UNION ALL ")
                + " ORDER BY k LIMIT 10";
            measure_six(
                &db,
                &format!("compound, {count} arms"),
                &text,
                &arms(),
                unit,
            );
        }
    }
    // A grouping in order, groups of 1, 100 and 10,000 rows (`ON_A_GUESS` not analysed).
    if runs("groups") {
        let groups = || {
            ways_seven(&[
                ("groups off", all_but(|o| o.groups = false)),
                ("guesses off", all_but(|o| o.guesses = false)),
            ])
        };
        for column in ["g1", "g100", "g10k", "g100s", "g10ks"] {
            let text = format!(
                "SELECT {column}, count(*), max(v) FROM grouped GROUP BY {column} LIMIT 10"
            );
            measure_six(&db, &format!("grouping, {column}"), &text, &groups(), unit);
        }
    }
    // Section 13's five forms at three windows, where an index holds the keys (`s`) and
    // where none does (`u`), an index answering the correlation (`r`) and none (`q`).
    if runs("rule14") {
        // `SQL_COSTS_FORMS`, the forms run, `|` between them (every one by default).
        let wanted = std::env::var("SQL_COSTS_FORMS").ok();
        let wanted = |form: &str| {
            wanted
                .as_deref()
                .is_none_or(|w| w.split('|').any(|f| f == form))
        };
        let rule = || {
            ways_seven(&[
                ("rule as it was", all_but(|o| o.sorted_blocks = false)),
                ("runs expected off", all_but(|o| o.runs_expected = false)),
            ])
        };
        for key in ["s", "u"] {
            for column in ["r", "q"] {
                for limit in [1, 10, 1_000] {
                    let forms = [
                        (
                            "EXISTS",
                            format!(
                                "SELECT o.id FROM outer_t o WHERE EXISTS (SELECT 1 FROM inner_t i \
                                 WHERE i.{column} = o.id) ORDER BY o.{key} LIMIT {limit}"
                            ),
                        ),
                        (
                            "NOT EXISTS",
                            format!(
                                "SELECT o.id FROM outer_t o WHERE NOT EXISTS (SELECT 1 FROM \
                                 inner_t i WHERE i.{column} = o.id) ORDER BY o.{key} LIMIT {limit}"
                            ),
                        ),
                        (
                            "IN",
                            format!(
                                "SELECT o.id FROM outer_t o WHERE o.v IN (SELECT i.w FROM inner_t i \
                                 WHERE i.{column} = o.id) ORDER BY o.{key} LIMIT {limit}"
                            ),
                        ),
                        (
                            "NOT IN",
                            format!(
                                "SELECT o.id FROM outer_t o WHERE o.v NOT IN (SELECT i.w FROM \
                                 inner_t i WHERE i.{column} = o.id) ORDER BY o.{key} LIMIT {limit}"
                            ),
                        ),
                        (
                            "scalar",
                            format!(
                                "SELECT o.id, (SELECT count(*) FROM inner_t i WHERE i.{column} = \
                                 o.id) FROM outer_t o ORDER BY o.{key} LIMIT {limit}"
                            ),
                        ),
                    ];
                    let no_key = format!(
                        "SELECT o.id FROM outer_t o WHERE EXISTS (SELECT 1 FROM inner_t i \
                         WHERE i.{column} = o.k) ORDER BY o.{key} LIMIT {limit}"
                    );
                    for (form, text) in forms.into_iter().chain([("EXISTS, no key", no_key)]) {
                        if !wanted(form) {
                            continue;
                        }
                        let label =
                            format!("rule 14, {form}, keys {key}, by {column}, LIMIT {limit}");
                        measure_six(&db, &label, &text, &rule(), unit);
                    }
                }
            }
        }
    }
    drop(db);
    drop(magoi);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Part seven (`docs/sql-ordered-reads-plan.md`, section 18), A before gate 1 and B before
/// gate 2: run by hand on the laptop server in a release build, `SQL_COSTS_DIR=<dir> cargo
/// test --release -p db sql_costs_part_seven -- --ignored --nocapture`, `SQL_COSTS_ROWS` the
/// rows (default `100000,1000000`), `SQL_COSTS_ONLY` `analysed` or `guessed` for one of the
/// two, `SQL_COSTS_SEVEN` the parts (`a`, `b`; both by default), `SQL_COSTS_B` B's groups
/// (`chains`, `arms`, `groups`, `rule14`; every one by default), `SQL_COSTS_FORMS` rule 14's
/// forms, `|` between them (`EXISTS`, `NOT EXISTS`, `IN`, `NOT IN`, `scalar`, `EXISTS, no
/// key`; every one by default).
#[test]
#[ignore = "a measurement, run by hand: docs/sql-ordered-reads-plan.md, section 18"]
fn sql_costs_part_seven() {
    let sizes: Vec<u64> = std::env::var("SQL_COSTS_ROWS")
        .unwrap_or_else(|_| "100000,1000000".to_string())
        .split(',')
        .map(|s| s.trim().parse().unwrap())
        .collect();
    let named = |name: &str, group: &str| {
        std::env::var(name)
            .ok()
            .is_none_or(|o| o.split(',').any(|g| g == group))
    };
    let only = |group: &str| named("SQL_COSTS_ONLY", group);
    let part = |group: &str| named("SQL_COSTS_SEVEN", group);
    let b_runs = |group: &str| named("SQL_COSTS_B", group);
    for &n in &sizes {
        for (analysed, group) in [(false, "guessed"), (true, "analysed")] {
            if !only(group) {
                continue;
            }
            if part("a") {
                seven_a(n, analysed);
            }
            if part("b") {
                seven_b(n, analysed, &b_runs);
            }
        }
    }
}
