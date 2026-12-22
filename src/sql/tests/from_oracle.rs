//! The oracle of the merges (`docs/sql-from-merge-plan.md`, section 15, `from_oracle`;
//! `FROM_ORACLE_SEED`, `FROM_ORACLE_N`): on `proof_oracle`'s tables, which have keys. Each
//! statement is drawn over two or three sources, joined as `join_oracle` joins them (a
//! comma, `CROSS JOIN`, `JOIN`, `LEFT JOIN`, `RIGHT JOIN`), with a `WHERE`, and at random a
//! grouping, a `DISTINCT`, sort keys and a window; then a subquery in `FROM` is put where
//! a source stands, by a coin each, one of: every column; columns moved, left out and
//! renamed; items that are expressions, constants, or divide; a `WHERE`, one that can fail
//! among them; sort keys, with a window and without; a `DISTINCT`; a grouping by a key and
//! by another column, with a `HAVING`; a join of two tables, inner and `LEFT`; a compound
//! of two arms, `UNION` and `UNION ALL`; a subquery in `FROM` of its own. Among them, the
//! shapes that must not merge and must carry nothing, drawn alone (`Probe`). Each
//! statement is run three ways: the reference (every table scanned and held, the loops as
//! written); `Rewrites::Proofs`, stages 1 and 3 alone; and `Rewrites::On`, at a factor of
//! 0, of `WALK_FACTOR` and of `u64::MAX`, the loops as written, with lookups, and as
//! the planner chooses them; as the planner chooses them also at the factor of the table's
//! length, and planned with no section of `docs/sql-heuristics-plan.md` on (`Tuning::NONE`)
//! at the three factors (its section 13).
//!
//! - **The rows of the three are one set**, each row as often. No statement drawn has
//!   values that rest on the order of its rows: the block around shows no column that is
//!   not a key under a grouping, compares only INTEGER items under a `DISTINCT`, and has
//!   no REAL; a subquery's own grouping, `DISTINCT` and plain `UNION` read their rows in
//!   row id order, by any access, and its window is over unique sort keys.
//! - **With a window**, each row given is one of the rows of the statement without its
//!   window, the count is the window's, and the rows are in the order of its sort keys.
//! - **Where no rule of this plan fired**, the text of `On`'s plan is `Proofs`', but for
//!   the mark (assumption 23), an `ids: sorted` line.
//! - **Errors**: with the loops as written, `Proofs` and `On` fail only where the
//!   reference fails; with the loops chosen, the rows are held wherever both run.
//! - **What fired**: each rule counted on the statements it fired on, above zero; each
//!   probe that must not merge merged nothing, and each that must carry nothing carried
//!   nothing.
//! - **What is known**: `check_known` on every statement's reference rows.
//! - **Counted** (`docs/sql-counts-plan.md`, section 12): every other statement, the loops
//!   as written with the merges, under `Counts::Always`, each table's read by cost, every
//!   range counted, and as each of its first four candidates, gives the reference's rows,
//!   and fails only where the same plan by the rule failed.
//! - **Handed on** (`docs/sql-from-rows-plan.md`, section 6): every run that hands the rows
//!   of a subquery in `FROM` on gives the rows it gives with every one held, in the same
//!   order (`support::run_both`, counted).

use std::cmp::Ordering;

use super::proof_oracle::tables;
use super::support::{
    ANALYSED_SEED, Facts, Sim, analysed, both, check_known, check_text, run_both, setup_tables,
};
use crate::model::tables::{Tx, Value};
use crate::sql::exec::note::{self, RULES, Rule};
use crate::sql::exec::{self, Factor, WALK_FACTOR};
use crate::sql::plan::{Choices, Counts, LoopOrder, Pick, Reads, Rewrites, Tuning};
use crate::sql::{self, Error, Params};
use crate::test_support::{Rng, reference_cmp};

/// The columns the block around names of each table, wrapped or not: the name, and
/// whether it is INTEGER (else TEXT).
type Columns = &'static [(&'static str, bool)];

const TABLES: [(&str, Columns); 4] = [
    (
        "k1",
        &[
            ("id", true),
            ("name", false),
            ("u", true),
            ("x", true),
            ("t", false),
        ],
    ),
    ("k2", &[("k1_id", true), ("y", true), ("s", false)]),
    ("k3", &[("k1_id", true), ("z", true), ("w", false)]),
    ("k4", &[("id", true), ("s", false)]),
];

/// For each table: a key to sort by with no tie, one with ties, a column that has a 0
/// (which a division can fail by), and conditions on its own columns.
const SORTS: [(&str, &str, &str, &[&str]); 4] = [
    (
        "id",
        "x",
        "x",
        &[
            "x > 0",
            "u IS NOT NULL",
            "id < 8",
            "name = 'a'",
            "t IS NULL",
            "a <> 3",
        ],
    ),
    ("k1_id", "y", "y", &["y > 0", "s IS NOT NULL", "k1_id <= 5"]),
    (
        "z, k1_id",
        "z",
        "z",
        &["z >= 1", "w <> 'a'", "k1_id IS NOT NULL"],
    ),
    ("id", "s COLLATE nocase", "id", &["s > 'a'", "id <> 3"]),
];

/// The probes, each a shape drawn alone: what must not merge, and what must carry
/// nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Probe {
    Window,
    Grouping,
    Distinct,
    Compound,
    JoinUnderLeft,
    ConstantPastLeft,
    SortUnderGrouping,
    ItemWithSubquery,
    RunForEachRow,
    WhereOnFilled,
    OtherCollation,
    CanFail,
    OneGroup,
}

const PROBES: [Probe; 13] = [
    Probe::Window,
    Probe::Grouping,
    Probe::Distinct,
    Probe::Compound,
    Probe::JoinUnderLeft,
    Probe::ConstantPastLeft,
    Probe::SortUnderGrouping,
    Probe::ItemWithSubquery,
    Probe::RunForEachRow,
    Probe::WhereOnFilled,
    Probe::OtherCollation,
    Probe::CanFail,
    Probe::OneGroup,
];

impl Probe {
    /// Whether nothing may be merged, and whether nothing may be carried in.
    fn must_not(self) -> (bool, bool) {
        match self {
            Probe::Window => (true, true),
            Probe::Grouping | Probe::Distinct | Probe::Compound => (true, false),
            Probe::JoinUnderLeft | Probe::ConstantPastLeft => (true, false),
            Probe::SortUnderGrouping | Probe::ItemWithSubquery | Probe::OneGroup => (true, false),
            Probe::RunForEachRow => (true, true),
            Probe::WhereOnFilled | Probe::OtherCollation | Probe::CanFail => (false, true),
        }
    }
}

/// A statement drawn: its text with and without its window, the sort keys' result
/// columns, whether each result column is INTEGER, its window, and the probe it is.
struct Q {
    text: String,
    whole: String,
    keys: Vec<(usize, bool)>,
    window: Option<(u64, u64)>,
    probe: Option<Probe>,
}

impl Q {
    /// How two result rows compare by the sort keys.
    fn compare(&self, a: &[Value], b: &[Value]) -> Ordering {
        for &(c, desc) in &self.keys {
            let o = reference_cmp(false, &a[c], &b[c]);
            let o = if desc { o.reverse() } else { o };
            if o != Ordering::Equal {
                return o;
            }
        }
        Ordering::Equal
    }
}

fn int(rng: &mut Rng) -> i64 {
    rng.below(9) as i64 - 1
}

fn text_value(rng: &mut Rng) -> &'static str {
    ["a", "A", "b", "B", "c", "p", "q", "x"][rng.below(8) as usize]
}

/// A condition on the column `c` of the source going by `a`.
fn condition(rng: &mut Rng, a: &str, c: &str, is_int: bool) -> String {
    if is_int {
        let k = int(rng);
        match rng.below(9) {
            0 => format!("{a}.{c} = {k}"),
            1 => format!("{a}.{c} < {k}"),
            2 => format!("{a}.{c} >= {k}"),
            3 => format!("{a}.{c} <> {k}"),
            4 => format!("{a}.{c} IS NULL"),
            5 => format!("{a}.{c} BETWEEN {k} AND {}", k + 2),
            6 => format!("{a}.{c} IN ({k}, {})", k + 3),
            // One that can fail.
            7 => format!("10 / {a}.{c} > {k}"),
            _ => format!("{a}.{c} + 1 > {k}"),
        }
    } else {
        let v = text_value(rng);
        match rng.below(5) {
            0 => format!("{a}.{c} = '{v}'"),
            1 => format!("{a}.{c} COLLATE binary = '{v}'"),
            2 => format!("{a}.{c} IS NOT NULL"),
            3 => format!("{a}.{c} > '{v}'"),
            _ => format!("{a}.{c} IN ('{v}', 'c')"),
        }
    }
}

/// An item for the column `name`, INTEGER or not, of the table `t`.
fn item(rng: &mut Rng, t: usize, name: &str, is_int: bool) -> String {
    let zero = SORTS[t].2;
    match (is_int, rng.below(10)) {
        (_, 0..=4) => name.to_string(),
        (true, 5) => format!("{name} + 1 AS {name}"),
        (true, 6) => format!("coalesce({name}, 0) AS {name}"),
        (true, 7) => format!("{} AS {name}", int(rng)),
        (true, 8) => format!("100 / {zero} AS {name}"),
        (true, _) => format!("CAST(NULL AS INTEGER) AS {name}"),
        (false, 5) => format!("upper({name}) AS {name}"),
        (false, 6) => format!("{name} COLLATE binary AS {name}"),
        (false, 7) => format!("'q' AS {name}"),
        (false, _) => format!("coalesce({name}, 'z') AS {name}"),
    }
}

/// The items of a subquery of the table `t` that gives its columns: each an item of its
/// own, two INTEGER ones swapped by a coin, an extra column by a coin, in an order drawn.
fn items(rng: &mut Rng, t: usize) -> Vec<String> {
    let columns = TABLES[t].1;
    let mut out: Vec<String> = (columns.iter())
        .map(|&(name, is_int)| item(rng, t, name, is_int))
        .collect();
    let ints: Vec<usize> = (0..columns.len()).filter(|&c| columns[c].1).collect();
    if ints.len() >= 2 && rng.one_in(4) {
        let (p, q) = (ints[0], ints[1]);
        out[p] = format!("{} AS {}", columns[q].0, columns[p].0);
        out[q] = format!("{} AS {}", columns[p].0, columns[q].0);
    }
    if t == 0 && rng.one_in(3) {
        out.push("a".to_string());
    }
    for i in (1..out.len()).rev() {
        out.swap(i, rng.below(i as u64 + 1) as usize);
    }
    out
}

/// Each column of the table `t`, bare, qualified by `q` where given.
fn bare(t: usize, q: Option<&str>) -> Vec<String> {
    (TABLES[t].1.iter())
        .map(|(name, _)| match q {
            Some(q) => format!("{q}.{name} AS {name}"),
            None => name.to_string(),
        })
        .collect()
}

/// A `WHERE` of `n` conditions of the table `t`'s own, one that can fail among them by a
/// coin.
fn own_where(rng: &mut Rng, t: usize, n: usize) -> String {
    let mut list: Vec<String> = (0..n)
        .map(|_| {
            let all = SORTS[t].3;
            all[rng.below(all.len() as u64) as usize].to_string()
        })
        .collect();
    if rng.one_in(4) {
        list.push(format!("10 / {} > 1", SORTS[t].2));
    }
    match list.is_empty() {
        true => String::new(),
        false => format!(" WHERE {}", list.join(" AND ")),
    }
}

/// A subquery in `FROM` of the table `t` that gives its columns, by a shape drawn, nested
/// up to `depth` more.
fn wrapped(rng: &mut Rng, t: usize, depth: u32) -> String {
    let name = TABLES[t].0;
    match rng.below(13) {
        0 => format!("SELECT * FROM {name}"),
        1 | 2 => format!("SELECT {} FROM {name}", items(rng, t).join(", ")),
        3 | 4 => {
            let n = 1 + rng.below(2) as usize;
            format!(
                "SELECT {} FROM {name}{}",
                items(rng, t).join(", "),
                own_where(rng, t, n)
            )
        }
        // Sort keys, without a window (no tie needed) and with one (no tie).
        5 => format!("SELECT * FROM {name} ORDER BY {}", SORTS[t].1),
        6 => format!(
            "SELECT {} FROM {name} ORDER BY {} LIMIT {}",
            items(rng, t).join(", "),
            SORTS[t].0,
            1 + rng.below(5)
        ),
        7 => {
            // A `DISTINCT` that collapses rows: its first column a constant.
            let mut list = bare(t, None);
            list[0] = format!("0 AS {}", TABLES[t].1[0].0);
            format!(
                "SELECT DISTINCT {} FROM {name}{}",
                list.join(", "),
                own_where(rng, t, 1)
            )
        }
        8 => grouped(rng, t),
        9 => joined(rng, t),
        10 => {
            let op = ["UNION", "UNION ALL"][rng.below(2) as usize];
            let list = bare(t, None).join(", ");
            format!(
                "SELECT {list} FROM {name}{} {op} SELECT {list} FROM {name}{}",
                own_where(rng, t, 1),
                own_where(rng, t, 1)
            )
        }
        _ if depth > 0 => {
            let inner = wrapped(rng, t, depth - 1);
            match rng.one_in(2) {
                true => format!("SELECT * FROM ({inner}) i"),
                false => format!(
                    "SELECT {} FROM ({inner}) i WHERE i.{} IS NOT NULL",
                    bare(t, Some("i")).join(", "),
                    TABLES[t].1[0].0
                ),
            }
        }
        _ => format!("SELECT * FROM {name}"),
    }
}

/// A grouping of the table `t` that gives its columns: by its key, or by another column,
/// the others aggregates, with a `HAVING` by a coin.
fn grouped(rng: &mut Rng, t: usize) -> String {
    let (name, columns) = TABLES[t];
    let by = match (t, rng.one_in(2)) {
        (0, true) => "id",
        (0, false) => "x",
        (1, true) => "k1_id",
        (1, false) => "y",
        (2, _) => ["k1_id", "z"][rng.below(2) as usize],
        _ => "id",
    };
    let list: Vec<String> = (columns.iter())
        .map(|&(c, is_int)| match (c == by, is_int, rng.below(3)) {
            (true, _, _) => c.to_string(),
            (false, true, 0) => format!("count(*) AS {c}"),
            (false, true, 1) => format!("sum({c}) AS {c}"),
            (false, true, _) => format!("max({c}) AS {c}"),
            (false, false, 0) => c.to_string(),
            (false, false, _) => format!("min({c}) AS {c}"),
        })
        .collect();
    let having = match rng.below(3) {
        0 => " HAVING count(*) > 1".to_string(),
        1 => format!(" HAVING max({}) > {}", SORTS[t].2, int(rng)),
        _ => String::new(),
    };
    let n = usize::from(rng.one_in(2));
    format!(
        "SELECT {} FROM {name}{} GROUP BY {by}{having}",
        list.join(", "),
        own_where(rng, t, n)
    )
}

/// A join of two tables that gives the table `t`'s columns, inner or `LEFT`.
fn joined(rng: &mut Rng, t: usize) -> String {
    let kind = ["JOIN", "LEFT JOIN"][rng.below(2) as usize];
    match t {
        0 => format!(
            "SELECT k1.id AS id, k1.name AS name, k1.u AS u, k2.y AS x, k2.s AS t \
             FROM k1 {kind} k2 ON k2.k1_id = k1.id"
        ),
        1 => format!(
            "SELECT k2.k1_id AS k1_id, k3.z AS y, k2.s AS s FROM k2 {kind} k3 ON k3.k1_id = k2.k1_id"
        ),
        2 => format!(
            "SELECT k3.k1_id AS k1_id, k3.z AS z, k1.t AS w FROM k3 {kind} k1 ON k1.id = k3.k1_id"
        ),
        _ => format!("SELECT k4.id AS id, k1.t AS s FROM k4 {kind} k1 ON k1.id = k4.id"),
    }
}

/// A statement drawn: by a share a probe, else two or three sources, each wrapped by a
/// coin, joined, with a `WHERE` and a tail.
fn draw(rng: &mut Rng) -> Q {
    if rng.one_in(4) {
        let probe = PROBES[rng.below(PROBES.len() as u64) as usize];
        return probed(probe, rng);
    }
    let n = 2 + rng.below(2) as usize;
    let mut from = String::new();
    // Each source: its table and the name it goes by.
    let mut sources: Vec<(usize, String)> = Vec::new();
    for i in 0..n {
        let t = rng.below(4) as usize;
        let alias = format!("a{i}");
        let source = match rng.below(10) {
            0..=5 => format!("({}) {alias}", wrapped(rng, t, 2)),
            _ => format!("{} {alias}", TABLES[t].0),
        };
        if i == 0 {
            from.push_str(&source);
        } else {
            let kind = [
                "",
                "CROSS JOIN",
                "JOIN",
                "JOIN",
                "LEFT JOIN",
                "LEFT JOIN",
                "RIGHT JOIN",
            ][rng.below(7) as usize];
            if kind.is_empty() {
                from.push_str(&format!(", {source}"));
            } else if kind == "CROSS JOIN" {
                from.push_str(&format!(" CROSS JOIN {source}"));
            } else {
                // An equality with an earlier source, and by a coin a condition of its own.
                let (pt, pa) = &sources[rng.below(i as u64) as usize];
                let mine = int_column(rng, t);
                let theirs = int_column(rng, *pt);
                let mut on = format!("{alias}.{mine} = {pa}.{theirs}");
                if rng.one_in(2) {
                    let (c, is_int) = column(rng, t);
                    on.push_str(&format!(" AND {}", condition(rng, &alias, c, is_int)));
                }
                from.push_str(&format!(" {kind} {source} ON {on}"));
            }
        }
        sources.push((t, alias));
    }
    let mut filter: Vec<String> = Vec::new();
    for _ in 0..rng.below(4) {
        let (t, a) = &sources[rng.below(n as u64) as usize];
        if rng.one_in(4) {
            let (u, b) = &sources[rng.below(n as u64) as usize];
            if a != b {
                filter.push(format!(
                    "{a}.{} = {b}.{}",
                    int_column(rng, *t),
                    int_column(rng, *u)
                ));
                continue;
            }
        }
        let (c, is_int) = column(rng, *t);
        let one = condition(rng, a, c, is_int);
        if rng.one_in(6) {
            let (c, is_int) = column(rng, *t);
            filter.push(format!("({one} OR {})", condition(rng, a, c, is_int)));
        } else {
            filter.push(one);
        }
    }
    // The tail: a grouping, a `DISTINCT` of INTEGER items, or the items as they are.
    let (items, ints): (Vec<String>, Vec<bool>) = match rng.below(5) {
        0 => {
            let (t, a) = &sources[rng.below(n as u64) as usize];
            let key = format!("{a}.{}", int_column(rng, *t));
            let (u, b) = &sources[rng.below(n as u64) as usize];
            let other = format!("{b}.{}", int_column(rng, *u));
            let having = match rng.one_in(3) {
                true => " HAVING count(*) > 1",
                false => "",
            };
            let items = [
                format!("{key} AS c0"),
                "count(*) AS c1".to_string(),
                format!("sum({other}) AS c2"),
                format!("max({other}) AS c3"),
            ];
            let text = format!("{} GROUP BY {key}{having}", items.join(", "));
            (vec![text], vec![true; 4])
        }
        1 => {
            let mut items = Vec::new();
            for k in 0..1 + rng.below(3) as usize {
                let (t, a) = &sources[rng.below(n as u64) as usize];
                items.push(format!("{a}.{} AS c{k}", int_column(rng, *t)));
            }
            let ints = vec![true; items.len()];
            (vec![format!("DISTINCT {}", items.join(", "))], ints)
        }
        _ => {
            let mut items = Vec::new();
            let mut ints = Vec::new();
            for (t, a) in &sources {
                for &(c, is_int) in TABLES[*t].1 {
                    if rng.one_in(3) {
                        continue;
                    }
                    items.push(format!("{a}.{c} AS c{}", items.len()));
                    ints.push(is_int);
                }
            }
            if items.is_empty() {
                items.push(format!(
                    "{}.{} AS c0",
                    sources[0].1, TABLES[sources[0].0].1[0].0
                ));
                ints.push(TABLES[sources[0].0].1[0].1);
            }
            (vec![items.join(", ")], ints)
        }
    };
    let select = items[0].clone();
    let mut keys = Vec::new();
    let mut window = None;
    if rng.one_in(3) {
        for (c, &is_int) in ints.iter().enumerate() {
            if is_int && rng.one_in(2) {
                keys.push((c, rng.one_in(3)));
            }
        }
        if rng.one_in(2) {
            window = Some((1 + rng.below(4), rng.below(2)));
        }
    }
    let where_ = match filter.is_empty() {
        true => String::new(),
        false => format!(" WHERE {}", filter.join(" AND ")),
    };
    let (text, whole) = tail(&select, &from, &where_, &keys, window);
    Q {
        text,
        whole,
        keys,
        window,
        probe: None,
    }
}

/// A statement's text with and without its window.
fn tail(
    select: &str,
    from: &str,
    where_: &str,
    keys: &[(usize, bool)],
    window: Option<(u64, u64)>,
) -> (String, String) {
    let (from, group) = match select.split_once(" GROUP BY ") {
        Some((items, group)) => (format!("SELECT {items} FROM {from}"), group.to_string()),
        None => (format!("SELECT {select} FROM {from}"), String::new()),
    };
    let mut text = format!("{from}{where_}");
    if !group.is_empty() {
        text.push_str(&format!(" GROUP BY {group}"));
    }
    if !keys.is_empty() {
        let keys: Vec<String> = (keys.iter())
            .map(|(c, desc)| format!("c{c}{}", if *desc { " DESC" } else { "" }))
            .collect();
        text.push_str(&format!(" ORDER BY {}", keys.join(", ")));
    }
    let whole = text.clone();
    if let Some((count, offset)) = window {
        text.push_str(&format!(" LIMIT {count} OFFSET {offset}"));
    }
    (text, whole)
}

/// An INTEGER column of the table `t`.
fn int_column(rng: &mut Rng, t: usize) -> &'static str {
    let ints: Vec<&str> = (TABLES[t].1.iter())
        .filter(|(_, is_int)| *is_int)
        .map(|(c, _)| *c)
        .collect();
    ints[rng.below(ints.len() as u64) as usize]
}

/// A column of the table `t`, and whether it is INTEGER.
fn column(rng: &mut Rng, t: usize) -> (&'static str, bool) {
    let columns = TABLES[t].1;
    columns[rng.below(columns.len() as u64) as usize]
}

/// A probe's statement.
fn probed(probe: Probe, rng: &mut Rng) -> Q {
    let k = int(rng);
    let text = match probe {
        Probe::Window => format!(
            "SELECT a1.id AS c0, a1.x AS c1 FROM (SELECT * FROM k1 ORDER BY id LIMIT 4) a1 \
             WHERE a1.x > {k}"
        ),
        Probe::Grouping => format!(
            "SELECT a1.x AS c0, a1.u AS c1 FROM (SELECT x, count(*) AS u FROM k1 GROUP BY x) a1 \
             WHERE a1.x > {k}"
        ),
        Probe::Distinct => {
            format!("SELECT a1.x AS c0 FROM (SELECT DISTINCT x FROM k1) a1 WHERE a1.x <> {k}")
        }
        Probe::Compound => format!(
            "SELECT a1.id AS c0 FROM (SELECT id FROM k1 UNION ALL SELECT k1_id FROM k2) a1 \
             WHERE a1.id > {k}"
        ),
        Probe::JoinUnderLeft => "SELECT a0.z AS c0, a1.y AS c1 FROM k3 a0 LEFT JOIN \
             (SELECT k1.id AS id, k2.y AS y FROM k1 JOIN k2 ON k2.k1_id = k1.id) a1 \
             ON a1.id = a0.k1_id"
            .to_string(),
        Probe::ConstantPastLeft => format!(
            "SELECT a0.z AS c0, a1.x AS c1 FROM k3 a0 LEFT JOIN (SELECT id, {k} AS x FROM k1) a1 \
             ON a1.id = a0.k1_id"
        ),
        Probe::SortUnderGrouping => "SELECT a1.x AS c0, count(*) AS c1 FROM \
             (SELECT * FROM k1 ORDER BY t) a1 GROUP BY a1.x"
            .to_string(),
        Probe::ItemWithSubquery => format!(
            "SELECT a1.id AS c0, a1.u AS c1 FROM (SELECT id, (SELECT max(y) FROM k2) AS u FROM k1) a1 \
             WHERE a1.id > {k}"
        ),
        Probe::RunForEachRow => "SELECT a0.id AS c0 FROM k1 a0 WHERE EXISTS \
             (SELECT 1 FROM (SELECT * FROM k2) a1 WHERE a1.k1_id = a0.id)"
            .to_string(),
        // A condition that refuses no NULL, so that the join stays outer.
        Probe::WhereOnFilled => format!(
            "SELECT a0.z AS c0, a1.x AS c1 FROM k3 a0 LEFT JOIN (SELECT DISTINCT id, x FROM k1) a1 \
             ON a1.id = a0.k1_id WHERE (a1.x IS NULL OR a1.x > {k})"
        ),
        Probe::OtherCollation => {
            let v = text_value(rng);
            format!(
                "SELECT a1.id AS c0 FROM (SELECT DISTINCT 0 AS id, s COLLATE nocase AS s FROM k4) a1 \
                 WHERE a1.s COLLATE binary = '{v}'"
            )
        }
        // The review: over no row a grouping with no `GROUP BY` shows a row of NULLs.
        Probe::OneGroup => format!(
            "SELECT count(*) AS c0, a1.x AS c1 FROM (SELECT id, {k} AS x FROM k1 WHERE id > {}) a1",
            8 + rng.below(4)
        ),
        Probe::CanFail => {
            format!("SELECT a1.x AS c0 FROM (SELECT DISTINCT x FROM k1) a1 WHERE 10 / a1.x > {k}")
        }
    };
    Q {
        whole: text.clone(),
        text,
        keys: Vec::new(),
        window: None,
        probe: Some(probe),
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

/// `rewrites`, the loops as written.
fn written(rewrites: Rewrites, reads: Reads) -> Choices {
    Choices {
        order: LoopOrder::Written,
        rewrites,
        reads,
        ..Choices::default()
    }
}

/// What `text` gives planned by `choices` and run at `factor`: its rows or its evaluation's
/// error, its plan's text, and what each rule fired while it was planned.
fn rows(
    tx: &mut Tx<Sim>,
    text: &str,
    choices: &Choices,
    factor: impl Into<Factor>,
) -> (Result<Vec<Vec<Value>>, Error>, String, [u64; RULES]) {
    let prepared = sql::prepare(text).unwrap();
    note::rules();
    let plan = sql::create_plan_with(tx, &prepared, &Params::new(), choices)
        .unwrap_or_else(|e| panic!("{text}: {e:?}"));
    let fired = note::rules();
    let lines = check_text(&plan);
    let result = run_both(tx, plan, factor, exec::HOLD_BYTES).map(|r| r.rows().to_vec());
    if let Err(err) = &result
        && !matches!(err, Error::Evaluation { .. })
    {
        panic!("{text}: {err:?}");
    }
    (result, lines, fired)
}

/// `rows` sorted, so that two lists of the same rows are equal.
fn sorted(rows: &[Vec<Value>]) -> Vec<String> {
    let mut all: Vec<String> = rows.iter().map(|r| format!("{r:?}")).collect();
    all.sort();
    all
}

/// The text of a plan without its `ids: sorted` lines, which the mark adds.
fn unmarked(text: &str) -> String {
    (text.lines())
        .filter(|l| l.trim() != "ids: sorted")
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Debug, Default)]
struct Seen {
    statements: u64,
    reference_failed: u64,
    inner_failed: u64,
    /// The runs with the merges that failed where `Proofs` ran, a `RIGHT` join made inner.
    inner_merged_failed: u64,
    windows: u64,
    chosen_failed: u64,
    unchanged: u64,
    probes: u64,
    /// The statements each rule fired on, in the order of `note::Rule`.
    fired: [u64; RULES],
    /// The plans by cost under `Counts::Always` that counted a range, and the statements
    /// whose plans as their first and their second candidates differed.
    counted: u64,
    two_candidates: u64,
    /// Statements planned again after `ANALYZE`, the loops chosen
    /// (`docs/sql-statistics-plan.md`, section 12), and those whose plan read a table's
    /// rows from its statistics, and those that failed, as the loops chosen can.
    analysed_ran: u64,
    analysed_met: u64,
    analysed_failed: u64,
    /// Runs with the loops chosen that ran, planned with no section of
    /// `docs/sql-heuristics-plan.md` on, and as chosen at the factor of the table's length
    /// (its section 13).
    untuned: u64,
    measured: u64,
}

#[test]
fn the_merges_give_the_references_rows() {
    let (_c, _magoi, db) = setup_tables("sql_from_oracle");
    let seed = std::env::var("FROM_ORACLE_SEED")
        .ok()
        .and_then(|n| n.parse().ok());
    let mut rng = Rng::new(seed.unwrap_or(20_261_128));
    let count: usize = std::env::var("FROM_ORACLE_N")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(500);
    let mut tx = db.begin().unwrap();
    tables(&mut tx);
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    let mut with_statistics = analysed(&db);
    let mut share = Rng::new(ANALYSED_SEED);
    let mut facts = Facts::default();
    let mut seen = Seen::default();
    let as_chosen = Choices::default();
    let untuned = Choices {
        tuning: Some(Tuning::NONE),
        ..Choices::default()
    };
    for _ in 0..count {
        let q = draw(&mut rng);
        let text = &q.text;
        seen.statements += 1;
        seen.windows += u64::from(q.window.is_some());
        seen.probes += u64::from(q.probe.is_some());
        let (want, _, _) = rows(&mut tx, text, &reference(), 0);
        let Ok(want) = want else {
            seen.reference_failed += 1;
            // Where the reference fails, the others may give anything; they plan.
            let _ = rows(&mut tx, text, &Choices::default(), WALK_FACTOR);
            continue;
        };
        check_known(&tx, text, &want, true, &mut facts);
        let all = match q.window {
            Some(_) => rows(&mut tx, &q.whole, &reference(), 0).0.ok(),
            None => Some(want.clone()),
        };
        let as_the_reference = |got: &[Vec<Value>], what: &str| {
            for pair in got.windows(2) {
                assert_ne!(
                    q.compare(&pair[0], &pair[1]),
                    Ordering::Greater,
                    "{what}: out of order: {pair:?}"
                );
            }
            match (q.window, &all) {
                (None, _) => assert_eq!(sorted(got), sorted(&want), "{what}"),
                (Some((count, offset)), Some(all)) => {
                    let n = (count as usize).min(all.len().saturating_sub(offset as usize));
                    assert_eq!(got.len(), n, "{what}: {got:?} of {all:?}");
                    let mut left = sorted(all);
                    for row in got {
                        let r = format!("{row:?}");
                        let at = (left.iter().position(|l| *l == r))
                            .unwrap_or_else(|| panic!("{what}: {row:?} not of {all:?}"));
                        left.remove(at);
                    }
                }
                (Some((count, _)), None) => assert!(got.len() as u64 <= count, "{what}"),
            }
        };
        let mut fired = [0; RULES];
        // Whether the loops as written with the merges failed at `WALK_FACTOR`.
        let mut on_failed = false;
        for factor in [0, WALK_FACTOR, u64::MAX] {
            let (proofs, proofs_text, p) = rows(
                &mut tx,
                text,
                &written(Rewrites::Proofs, Reads::Chosen),
                factor,
            );
            // A `RIGHT` join stage 3 made inner is read in a new order even as written,
            // which can fail where the reference runs (`docs/sql-proofs-plan.md`, section
            // 17). Any other outer join made inner runs where the reference runs, its
            // waiting conjunct after its `ON`'s in a filter taken in turn, an `AND` among
            // them too (the plan's "The second review"). The excuse is the statement's: one
            // with a `RIGHT JOIN` whose `LEFT` join was the one made inner is excused too.
            let made_inner = text.contains("RIGHT JOIN") && p[Rule::Inner as usize] > 0;
            let what = format!("{text}, under Proofs at {factor}");
            let proofs_failed = match proofs {
                Ok(proofs) => {
                    as_the_reference(&proofs, &what);
                    false
                }
                Err(_) if made_inner => {
                    seen.inner_failed += 1;
                    true
                }
                Err(e) => panic!("{what}: {e:?}"),
            };
            for reads in [Reads::Chosen, Reads::Lookups] {
                let (on, on_text, f) = rows(&mut tx, text, &written(Rewrites::On, reads), factor);
                let what = format!("{text}, with the merges at {factor}, {reads:?}");
                if factor == WALK_FACTOR && reads == Reads::Chosen {
                    on_failed = on.is_err();
                }
                match on {
                    Ok(on) => as_the_reference(&on, &format!("{what}\n{on_text}")),
                    // Only where stage 3 failed too, or where it made a `RIGHT` join inner,
                    // read in a new order (the guide's section 5.6): there a merge can take
                    // away what let `Proofs` run, an item that is no bare column leaving
                    // the class an inferred condition came by (the plan's "The second
                    // review", at `FROM_ORACLE_SEED=7`).
                    Err(_) if proofs_failed => {}
                    Err(_) if text.contains("RIGHT JOIN") && f[Rule::Inner as usize] > 0 => {
                        seen.inner_merged_failed += 1;
                    }
                    Err(e) => panic!(
                        "{what}: failed where the reference ran: {e:?}\n{on_text}\n\
                         under Proofs:\n{proofs_text}"
                    ),
                }
                if reads == Reads::Chosen {
                    if f[Rule::FromMerged as usize] == 0
                        && f[Rule::Carried as usize] == 0
                        && f[Rule::FromMergedRun as usize] == 0
                    {
                        assert_eq!(
                            unmarked(&on_text),
                            unmarked(&proofs_text),
                            "{text}: no rule fired, and another plan"
                        );
                        seen.unchanged += u64::from(factor == 0);
                    }
                    for (a, b) in fired.iter_mut().zip(f) {
                        *a = (*a).max(b);
                    }
                }
            }
        }
        // The loops as the planner chooses them: the rows wherever both run.
        let (chosen, chosen_text, also) = rows(&mut tx, text, &Choices::default(), WALK_FACTOR);
        match chosen {
            Ok(got) => as_the_reference(&got, &format!("{text}, the loops chosen\n{chosen_text}")),
            Err(_) => seen.chosen_failed += 1,
        }
        for (f, a) in fired.iter_mut().zip(also) {
            *f = (*f).max(a);
        }
        // As chosen at the other two factors and at the factor of the table's length, and with
        // no section of `docs/sql-heuristics-plan.md` on at three factors (its section 13): the
        // rows wherever it runs, as the loops chosen.
        for (choices, factor) in [
            (&as_chosen, Factor::Fixed(0)),
            (&as_chosen, Factor::Fixed(u64::MAX)),
            (&as_chosen, Factor::Measured),
            (&untuned, Factor::Fixed(0)),
            (&untuned, Factor::Fixed(WALK_FACTOR)),
            (&untuned, Factor::Fixed(u64::MAX)),
        ] {
            let (got, got_text, _) = rows(&mut tx, text, choices, factor);
            if let Ok(got) = got {
                let tuning = choices.tuning;
                let what = format!("{text}, the loops chosen, {tuning:?} at {factor:?}");
                as_the_reference(&got, &format!("{what}\n{got_text}"));
                seen.untuned += u64::from(tuning.is_some());
                seen.measured += u64::from(factor == Factor::Measured);
            }
        }
        // A share planned again after `ANALYZE`, the loops chosen: the rows wherever it runs.
        if share.one_in(3) {
            note::analysed_reads();
            let (got, got_text, _) =
                rows(&mut with_statistics, text, &Choices::default(), WALK_FACTOR);
            seen.analysed_met += u64::from(note::analysed_reads() > 0);
            match got {
                Ok(got) => as_the_reference(&got, &format!("{text}, analysed\n{got_text}")),
                Err(_) => seen.analysed_failed += 1,
            }
            seen.analysed_ran += 1;
        }
        // Counted: every other statement under `Counts::Always`, by cost and as each of its
        // first four candidates.
        if seen.statements % 2 == 0 {
            let mut plans = Vec::new();
            for pick in [
                Pick::Chosen,
                Pick::Nth(0),
                Pick::Nth(1),
                Pick::Nth(2),
                Pick::Nth(3),
            ] {
                let picked = Choices {
                    counts: Some(Counts::Always),
                    pick: Some(pick),
                    ..written(Rewrites::On, Reads::Chosen)
                };
                note::counts();
                let (got, got_text, _) = rows(&mut tx, text, &picked, WALK_FACTOR);
                seen.counted += u64::from(pick == Pick::Chosen && note::counts() > 0);
                let what = format!("{text}, under Counts::Always, {pick:?}");
                match got {
                    Ok(got) => as_the_reference(&got, &format!("{what}\n{got_text}")),
                    Err(_) if on_failed => {}
                    Err(e) => panic!("{what}: failed where the rule's plan ran: {e:?}\n{got_text}"),
                }
                plans.push(got_text);
            }
            seen.two_candidates += u64::from(plans[1] != plans[2]);
        }
        for (s, f) in seen.fired.iter_mut().zip(fired) {
            *s += u64::from(f > 0);
        }
        if let Some(probe) = q.probe {
            let (no_merge, no_carry) = probe.must_not();
            if no_merge {
                assert_eq!(
                    fired[Rule::FromMerged as usize],
                    0,
                    "{text}: {probe:?} merged"
                );
            }
            if no_carry {
                assert_eq!(
                    fired[Rule::Carried as usize],
                    0,
                    "{text}: {probe:?} carried"
                );
            }
        }
    }
    let both = both();
    eprintln!("from_oracle, handed on: {both:?}");
    assert!(both.handed_on > 0, "{both:?}");
    eprintln!("from_oracle: {seen:?}");
    assert!(
        seen.statements as usize == count && seen.windows > 0 && seen.unchanged > 0,
        "{seen:?}"
    );
    assert!(seen.counted > 40 && seen.two_candidates > 5, "{seen:?}");
    assert!(
        seen.analysed_ran - seen.analysed_failed > 100 && seen.analysed_met > 5,
        "{seen:?}"
    );
    assert!(seen.untuned > 0 && seen.measured > 0, "{seen:?}");
    for rule in [
        Rule::FromMerged,
        Rule::Carried,
        Rule::Holder,
        Rule::Inferred,
    ] {
        assert!(
            seen.fired[rule as usize] > 0,
            "{rule:?} fired on none: {seen:?}"
        );
    }
    facts.require("from_oracle", &["not null", "unique"]);
}
