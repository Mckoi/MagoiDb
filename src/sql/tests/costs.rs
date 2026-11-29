//! The counts plan's measurement, part two (`docs/sql-counts-plan.md`, section 9), the
//! statistics plan's, part three (`docs/sql-statistics-plan.md`, section 9), and the
//! subquery-joins plan's, part four (`docs/sql-subquery-joins-plan.md`, section 20), at the end. Part two: each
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

use std::time::{Duration, Instant};

use crate::magoi::{LocalConfig, LocalConnector, Magoi, TreeCaps};
use crate::model::tables::{self, Column, Db, Index, TableDef, Type, Value};
use crate::sql::exec::{self, WALK_FACTOR};
use crate::sql::plan::estimate::SETS_OF_TEN;
use crate::sql::plan::{Choices, Counts, LoopOrder, Pick, Reads};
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
