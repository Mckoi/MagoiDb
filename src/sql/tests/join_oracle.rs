//! The reference of a join (`docs/sql-joins-plan.md`, section 12, `join_oracle`):
//! random joins of two to four sources over `model`'s columns, on three tables with
//! `oracle`'s indexes and one with none, each also joined to itself; each kind of join;
//! `ON`s and `WHERE`s of conjuncts an index answers with constants and with outer
//! columns, of others, and of `model`'s random BOOLEANs over the joined columns; and a
//! share of tails, groupings and `DISTINCT`s.
//!
//! - **The reference, for an order of the loops**, is written here apart from the
//!   layer: plain loops that recurse, each table's rows in row id order, every later
//!   table held whole, each conjunct at its place by section 5 (worked out again here),
//!   the groups' NULLs by section 11, and `model`'s evaluator. The tail, the grouping and
//!   `DISTINCT` are then the one-table query's over the joined rows: the same statement
//!   run on a table of the joined rows in the loops' order, its text padded so that its
//!   spans are the join's. Where the loops fail, a tail with no sort is held to the error
//!   of the first output that fails before the loops' error, or else that error; a
//!   `LIMIT` alone to the loops' error; anything else to some error the loops or the
//!   tail's expressions raise for the rows the loops gave first.
//! - **Five checks** (section 17): an order the runs allow, every table scanned and
//!   held, against the reference of that order, exactly; the same order with lookups and
//!   with the reads chosen, at three factors and three budgets, against it wherever it
//!   runs (with the proofs of `docs/sql-proofs-plan.md`, which keep every order the runs
//!   allowed: an outer join made inner, the `WHERE` lent to an `ON`); the order chosen
//!   against the order written, both held, wherever both run, for a statement whose rows
//!   do not rest on their order; every order chosen, under random lengths, one the runs
//!   allow, stage 1's rewrites alone (an outer join the proofs make inner frees its
//!   table); and the statement as the planner chooses it, the proofs on, its lengths read
//!   and random, against the order written held, as sets, wherever both run, for a
//!   statement whose rows do not rest on their order (the proofs' section 19).
//! - **As chosen at every factor** (`docs/sql-heuristics-plan.md`, section 13): the fifth
//!   check's statement as the planner chooses it, its lengths read, also at a factor of 0
//!   and of `u64::MAX` and at the factor of the table's length, and planned with no section
//!   of that plan on (`Tuning::NONE`) at the three factors, against the order written
//!   held, as sets, wherever both run.
//! - **Conditions inferred** (`docs/sql-conditions-plan.md`, section 8): one time in two, a
//!   column equal to the same column of another source, a chain of three now and then,
//!   with a condition of constants beside it, in the `WHERE` or in an `ON` of each kind
//!   of join, drawn apart from the rest; held to the reference as every join is.
//! - **A filter's conjuncts** (`docs/sql-filter-order-plan.md`, section 9): the first check
//!   takes them in the order written, as the reference's loops do, exactly, where they fail
//!   too; every other check in the default order, those that cannot fail first, held to it
//!   wherever it runs, which holds that plan's section 3: the same rows where the order
//!   written gives them.
//! - **A subquery in `FROM` that hands its rows on** (`docs/sql-from-rows-plan.md`, section
//!   6): every run of the first test that hands one's rows on gives the rows it gives with
//!   every one held, in the same order (`support::run_both`, counted). The other two tests
//!   draw no subquery in `FROM`.
//! - **And a fold**: where nothing fails, the rows are those of `FROM` folded from left
//!   to right, each join made of all it is written after (an inner join a filter of the
//!   pairs, `LEFT` keeping the left rows that match nothing, `RIGHT` the right ones), and
//!   then the `WHERE`: a reading of the joins that rests on no place.

use std::collections::BTreeMap;

use super::model::{self, COLUMNS, E, Failure, Gen, K, e, truth, write};
use super::oracle::{conjunct, indexes, row_conjunct};
use super::support::{
    ANALYSED_SEED, Facts, SUBJOINED_SEED, analysed, check_known, execute_written, subjoined_share,
    written,
};
use super::support::{Sim, both, run_both, setup_tables};
use crate::model::tables::{Column, Index, Table, TableDef, Tx, Type, Value};
use crate::sql::exec::note::{self, Rule};
use crate::sql::exec::{self, Factor, HOLD_BYTES, WALK_FACTOR};
use crate::sql::plan::{Choices, Counts, LoopOrder, Node, Pick, Reading, Reads, Rewrites, Tuning};
use crate::sql::{self, Error, Params};
use crate::test_support::Rng;

/// The tables: three with `oracle`'s indexes, and one with none.
const TABLES: [&str; 4] = ["ix", "jx", "kx", "sc"];

/// The rows of each table.
const ROWS: i64 = 6;

/// How many columns a source has: `model`'s.
const WIDTH: usize = COLUMNS.len();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    First,
    Comma,
    Cross,
    Inner,
    Left,
    Right,
}

/// A source of a random join: its table, its kind of join, its `ON`'s conjuncts, and
/// whether it is written as a subquery in `FROM` of every column of its table
/// (`docs/sql-from-merge-plan.md`, section 15), which the merges take into the join.
struct Source {
    table: usize,
    kind: Kind,
    on: Vec<E>,
    derived: bool,
}

/// An aggregate of a grouped share: its name and its argument, `None` for `count(*)`.
struct Agg {
    f: &'static str,
    arg: Option<E>,
}

/// What follows the `WHERE`.
enum Tail {
    None,
    /// A `LIMIT count OFFSET offset` alone.
    Limit(u64, u64),
    /// Sort keys and their directions, and a window.
    Order(Vec<(E, bool)>, Option<(u64, u64)>),
    /// `GROUP BY` keys, aggregates (written as items after the keys), whether `HAVING
    /// count(*) > 1` is written, and an `ORDER BY` of the items' aliases and a window.
    Grouped {
        keys: Vec<E>,
        aggs: Vec<Agg>,
        having: bool,
        order: Vec<(usize, bool)>,
        window: Option<(u64, u64)>,
    },
    /// `SELECT DISTINCT` of the items, and an `ORDER BY` of their aliases and a window.
    Distinct {
        order: Vec<(usize, bool)>,
        window: Option<(u64, u64)>,
    },
}

/// A random join.
struct Join {
    sources: Vec<Source>,
    filter: Vec<E>,
    items: Vec<E>,
    tail: Tail,
}

/// The field of column `c` of source `k`.
fn field(k: usize, c: usize) -> E {
    e(K::Field(format!("s{k}.{}", COLUMNS[c].0), k * WIDTH + c, c))
}

/// `x` with each of its columns a column of a random one of `seen` sources.
fn spread(g: &mut Gen, mut x: E, seen: usize) -> E {
    x.qualify(&mut |c| {
        let k = g.rng.below(seen as u64) as usize;
        (format!("s{k}.{}", COLUMNS[c].0), k * WIDTH + c)
    });
    x
}

/// A conjunct of the source `own` joined to one of the sources before it: a column
/// compared with the same column of the other, an INTEGER with a REAL, a `BETWEEN` or an
/// `IN` with an outer column among its values, an expression over an outer column, a
/// written collation; or one on a column of a source seen, with a constant, as `oracle`
/// makes them, a row of an index's columns one time in four (`row_conjunct`); a lookup's
/// column beside a row of the index's next column and another, which the index may cut;
/// or `model`'s random BOOLEAN over the sources seen.
fn random_conjunct(g: &mut Gen, own: usize, seen: usize) -> Vec<E> {
    let outer = |g: &mut Gen| g.rng.below(own.max(1) as u64) as usize;
    let column = |g: &mut Gen| 1 + g.rng.below(WIDTH as u64 - 1) as usize;
    let cmp = |op: &'static str, a: E, b: E| e(K::Cmp(op, Box::new(a), Box::new(b)));
    let x = match g.rng.below(11) {
        0..=2 if own > 0 => {
            let (c, o) = (column(g), outer(g));
            let op = g.pick(&["=", "=", "=", "<", "<=", ">", ">="]);
            if g.rng.one_in(2) {
                cmp(op, field(own, c), field(o, c))
            } else {
                cmp(op, field(o, c), field(own, c))
            }
        }
        3 if own > 0 => {
            let o = outer(g);
            let op = g.pick(&["=", "<", ">="]);
            if g.rng.one_in(2) {
                cmp(op, field(own, 1), field(o, 2))
            } else {
                cmp(op, field(own, 2), field(o, 1))
            }
        }
        4 if own > 0 => {
            let (c, o) = (column(g), outer(g));
            let ty = COLUMNS[c].1;
            let k = e(K::Lit(g.literal(ty)));
            match g.rng.below(3) {
                0 => e(K::Between(
                    Box::new(field(own, c)),
                    Box::new(field(o, c)),
                    Box::new(k),
                    g.rng.one_in(5),
                )),
                1 => e(K::Between(
                    Box::new(field(own, c)),
                    Box::new(k),
                    Box::new(field(o, c)),
                    false,
                )),
                _ => e(K::In(
                    Box::new(field(own, c)),
                    vec![field(o, c), k, field(o, c)],
                    g.rng.one_in(5),
                )),
            }
        }
        5 if own > 0 => {
            let o = outer(g);
            match g.rng.below(3) {
                // An expression over an outer column: no lookup takes it.
                0 => cmp(
                    "=",
                    field(own, 1),
                    e(K::Arith(
                        '+',
                        Box::new(field(o, 1)),
                        Box::new(e(K::Lit(Value::Integer(1)))),
                    )),
                ),
                // The two TEXT columns, of two collations, made to agree by a `COLLATE`.
                1 => cmp(
                    "=",
                    field(own, 3),
                    e(K::Collate(Box::new(field(o, 4)), "binary")),
                ),
                _ => cmp(
                    "=",
                    e(K::Collate(Box::new(field(own, 3)), "nocase")),
                    field(o, 3),
                ),
            }
        }
        6..=8 => {
            let k = if g.rng.one_in(2) {
                own
            } else {
                g.rng.below(seen as u64) as usize
            };
            let c = g.rng.below(WIDTH as u64) as usize;
            let indexes = indexes();
            let index = &indexes[g.rng.below(indexes.len() as u64) as usize];
            let focus: Vec<usize> = (index.columns().iter())
                .map(|name| COLUMNS.iter().position(|c| c.0 == name).unwrap())
                .collect();
            let mut x = if focus.len() > 1 && g.rng.one_in(4) {
                row_conjunct(g, &focus)
            } else {
                conjunct(g, c)
            };
            x.qualify(&mut |c| (format!("s{k}.{}", COLUMNS[c].0), k * WIDTH + c));
            x
        }
        // An index's first column joined to the same column of an outer source, and a
        // row of its second column and any other compared with constants: a lookup's
        // ranges, inside which the row is a bound whose key the index cuts unless the
        // other column is the index's third.
        9 if own > 0 => {
            let indexes = indexes();
            let index = &indexes[g.rng.below(indexes.len() as u64) as usize];
            let focus: Vec<usize> = (index.columns().iter())
                .map(|name| COLUMNS.iter().position(|c| c.0 == name).unwrap())
                .collect();
            if focus.len() < 2 {
                return vec![cmp("=", field(own, 1), field(outer(g), 1))];
            }
            let o = outer(g);
            let other = if focus.len() > 2 && g.rng.one_in(2) {
                focus[2]
            } else {
                column(g)
            };
            let mut row = row_conjunct(g, &[focus[1], other]);
            row.qualify(&mut |c| (format!("s{own}.{}", COLUMNS[c].0), own * WIDTH + c));
            e(K::Logic(
                true,
                vec![cmp("=", field(own, focus[0]), field(o, focus[0])), row],
            ))
        }
        _ => {
            let x = g.of(Type::Boolean, 2);
            spread(g, x, seen)
        }
    };
    x.conjuncts()
}

/// `j` with, one time in two, the shape a condition is inferred from
/// (`docs/sql-conditions-plan.md`, section 8): a column of one source equal to the same
/// column of another and, but one time in four, `oracle`'s conjunct on one of the two; one
/// time in three a third source equal to the second, a chain of three. In the `WHERE` or
/// in the `ON` of an inner, a `LEFT` or a `RIGHT` join, which names only the sources
/// before it and its own. Drawn by a generator of its own, so that every join drawn
/// before is drawn as it was.
fn with_equalities(extra: &mut Rng, j: &mut Join) {
    let mut g = Gen { rng: extra };
    if !g.rng.one_in(2) {
        return;
    }
    let n = j.sources.len();
    let ons: Vec<usize> = (0..n)
        .filter(|&k| matches!(j.sources[k].kind, Kind::Inner | Kind::Left | Kind::Right))
        .collect();
    // The `WHERE` one time in three, or where no source has an `ON`.
    let at = if ons.is_empty() || g.rng.one_in(3) {
        None
    } else {
        Some(g.pick(&ons))
    };
    // The sources it may name: every one for the `WHERE`, else those up to its own.
    let seen = at.map_or(n, |k| k + 1);
    let own = at.unwrap_or_else(|| g.rng.below(n as u64) as usize);
    let mut other = g.rng.below(seen as u64) as usize;
    if other == own {
        other = (own + 1) % seen;
    }
    let c = 1 + g.rng.below(WIDTH as u64 - 1) as usize;
    let cmp = |a: E, b: E| e(K::Cmp("=", Box::new(a), Box::new(b)));
    let mut list = vec![cmp(field(own, c), field(other, c))];
    if seen > 2 && g.rng.one_in(3) {
        let third = (0..seen).find(|&k| k != own && k != other).unwrap();
        list.push(cmp(field(other, c), field(third, c)));
    }
    if !g.rng.one_in(4) {
        let k = if g.rng.one_in(2) { own } else { other };
        let mut x = conjunct(&mut g, c);
        x.qualify(&mut |c| (format!("s{k}.{}", COLUMNS[c].0), k * WIDTH + c));
        list.push(x);
    }
    let into = match at {
        Some(k) => &mut j.sources[k].on,
        None => &mut j.filter,
    };
    for x in list {
        let place = g.rng.upto(into.len() as u64) as usize;
        into.insert(place, x);
    }
}

fn random_window(g: &mut Gen) -> (u64, u64) {
    let offset = if g.rng.one_in(2) { 0 } else { g.rng.below(4) };
    (offset, g.rng.below(6))
}

fn random_join(g: &mut Gen) -> Join {
    let n = 2 + g.rng.below(3) as usize;
    let mut sources = Vec::with_capacity(n);
    for k in 0..n {
        let kind = if k == 0 {
            Kind::First
        } else {
            g.pick(&[
                Kind::Comma,
                Kind::Cross,
                Kind::Inner,
                Kind::Inner,
                Kind::Inner,
                Kind::Left,
                Kind::Left,
                Kind::Right,
                Kind::Right,
            ])
        };
        let on = match kind {
            Kind::Inner | Kind::Left | Kind::Right => {
                let m = 1 + g.rng.below(3);
                (0..m).flat_map(|_| random_conjunct(g, k, k + 1)).collect()
            }
            _ => Vec::new(),
        };
        sources.push(Source {
            table: g.rng.below(TABLES.len() as u64) as usize,
            kind,
            on,
            derived: false,
        });
    }
    let filter = (0..g.rng.below(4))
        .flat_map(|_| {
            let own = g.rng.below(n as u64) as usize;
            random_conjunct(g, own, n)
        })
        .collect();
    let mut items: Vec<E> = (0..n).map(|k| field(k, 0)).collect();
    for _ in 0..g.rng.below(3) {
        let ty = g.any_type();
        let x = g.of(ty, 2);
        items.push(spread(g, x, n));
    }
    let tail = match g.rng.below(20) {
        0..=7 => Tail::None,
        8..=10 => {
            let (offset, count) = random_window(g);
            Tail::Limit(offset, count)
        }
        11..=13 => {
            let keys = (0..1 + g.rng.below(3))
                .map(|_| {
                    let x = if g.rng.one_in(2) {
                        field(
                            g.rng.below(n as u64) as usize,
                            g.rng.below(WIDTH as u64) as usize,
                        )
                    } else {
                        let ty = g.any_type();
                        let x = g.of(ty, 2);
                        let x = if x.is_integer_literal() {
                            e(K::Neg(Box::new(x)))
                        } else {
                            x
                        };
                        spread(g, x, n)
                    };
                    (x, g.rng.one_in(2))
                })
                .collect();
            let window = g.rng.one_in(2).then(|| random_window(g));
            Tail::Order(keys, window)
        }
        14..=17 => {
            let keys: Vec<E> = (0..g.rng.below(3))
                .map(|_| {
                    field(
                        g.rng.below(n as u64) as usize,
                        g.rng.below(WIDTH as u64) as usize,
                    )
                })
                .collect();
            let aggs: Vec<Agg> = (0..1 + g.rng.below(2))
                .map(|_| {
                    let f = g.pick(&["count", "count", "sum", "min", "max", "avg"]);
                    let arg = if f == "count" && g.rng.one_in(2) {
                        None
                    } else {
                        let c = match f {
                            "sum" | "avg" => g.pick(&[1, 2]),
                            _ => g.rng.below(WIDTH as u64) as usize,
                        };
                        Some(field(g.rng.below(n as u64) as usize, c))
                    };
                    Agg { f, arg }
                })
                .collect();
            let width = keys.len() + aggs.len();
            let order = (0..g.rng.below(3))
                .map(|_| (g.rng.below(width as u64) as usize, g.rng.one_in(2)))
                .collect();
            let window = g.rng.one_in(2).then(|| random_window(g));
            Tail::Grouped {
                keys,
                aggs,
                having: g.rng.one_in(3),
                order,
                window,
            }
        }
        _ => {
            let order = (0..g.rng.below(3))
                .map(|_| (g.rng.below(items.len() as u64) as usize, g.rng.one_in(2)))
                .collect();
            let window = g.rng.one_in(2).then(|| random_window(g));
            Tail::Distinct { order, window }
        }
    };
    Join {
        sources,
        filter,
        items,
        tail,
    }
}

/// The text of `j`'s select list, from `SELECT` on.
fn write_pre(j: &mut Join, text: &mut String) {
    text.push_str("SELECT ");
    let (keys, aggs) = match &mut j.tail {
        Tail::Distinct { .. } => {
            text.push_str("DISTINCT ");
            (None, None)
        }
        Tail::Grouped { keys, aggs, .. } => (Some(keys), Some(aggs)),
        _ => (None, None),
    };
    let mut i = 0;
    let sep = |text: &mut String, i: &mut usize| {
        if *i > 0 {
            text.push_str(", ");
        }
        *i += 1;
    };
    match (keys, aggs) {
        (Some(keys), Some(aggs)) => {
            for key in keys.iter_mut() {
                sep(text, &mut i);
                write(key, text);
                text.push_str(&format!(" AS c{}", i - 1));
            }
            for agg in aggs.iter_mut() {
                sep(text, &mut i);
                text.push_str(agg.f);
                text.push('(');
                match &mut agg.arg {
                    Some(arg) => write(arg, text),
                    None => text.push('*'),
                }
                text.push(')');
                text.push_str(&format!(" AS c{}", i - 1));
            }
        }
        _ => {
            for item in j.items.iter_mut() {
                sep(text, &mut i);
                write(item, text);
                text.push_str(&format!(" AS c{}", i - 1));
            }
        }
    }
}

/// The text of `j`'s `FROM` and `WHERE`.
fn write_from(j: &mut Join, text: &mut String) {
    text.push_str(" FROM ");
    for (k, source) in j.sources.iter_mut().enumerate() {
        let table = match source.derived {
            true => format!("(SELECT * FROM {})", TABLES[source.table]),
            false => TABLES[source.table].to_string(),
        };
        match source.kind {
            Kind::First => text.push_str(&format!("{table} s{k}")),
            Kind::Comma => text.push_str(&format!(", {table} s{k}")),
            Kind::Cross => text.push_str(&format!(" CROSS JOIN {table} s{k}")),
            Kind::Inner => text.push_str(&format!(" JOIN {table} s{k}")),
            Kind::Left => text.push_str(&format!(" LEFT JOIN {table} s{k}")),
            Kind::Right => text.push_str(&format!(" RIGHT JOIN {table} s{k}")),
        }
        for (i, x) in source.on.iter_mut().enumerate() {
            text.push_str(if i == 0 { " ON " } else { " AND " });
            write(x, text);
        }
    }
    for (i, x) in j.filter.iter_mut().enumerate() {
        text.push_str(if i == 0 { " WHERE " } else { " AND " });
        write(x, text);
    }
}

/// The text of `j`'s tail.
fn write_post(j: &mut Join, text: &mut String) {
    let order_of = |order: &[(usize, bool)], text: &mut String| {
        for (i, (item, descending)) in order.iter().enumerate() {
            text.push_str(if i == 0 { " ORDER BY " } else { ", " });
            text.push_str(&format!("c{item}"));
            if *descending {
                text.push_str(" DESC");
            }
        }
    };
    let window_of = |window: &Option<(u64, u64)>, text: &mut String| {
        if let Some((offset, count)) = window {
            text.push_str(&format!(" LIMIT {count} OFFSET {offset}"));
        }
    };
    match &mut j.tail {
        Tail::None => {}
        Tail::Limit(offset, count) => text.push_str(&format!(" LIMIT {count} OFFSET {offset}")),
        Tail::Order(keys, window) => {
            for (i, (key, descending)) in keys.iter_mut().enumerate() {
                text.push_str(if i == 0 { " ORDER BY " } else { ", " });
                write(key, text);
                if *descending {
                    text.push_str(" DESC");
                }
            }
            window_of(window, text);
        }
        Tail::Grouped {
            keys,
            having,
            order,
            window,
            ..
        } => {
            for (i, key) in keys.iter_mut().enumerate() {
                text.push_str(if i == 0 { " GROUP BY " } else { ", " });
                write(key, text);
            }
            if *having {
                text.push_str(" HAVING count(*) > 1");
            }
            order_of(order, text);
            window_of(window, text);
        }
        Tail::Distinct { order, window } => {
            order_of(order, text);
            window_of(window, text);
        }
    }
}

/// Every expression of the tail and the items, for the errors they can raise.
fn tail_expressions(j: &Join) -> Vec<&E> {
    let mut all: Vec<&E> = Vec::new();
    match &j.tail {
        Tail::Grouped { keys, aggs, .. } => {
            all.extend(keys);
            all.extend(aggs.iter().filter_map(|a| a.arg.as_ref()));
        }
        Tail::Order(keys, _) => {
            all.extend(&j.items);
            all.extend(keys.iter().map(|(k, _)| k));
        }
        _ => all.extend(&j.items),
    }
    all
}

/// Each `ON`'s place in the order written and how it is joined, for the reference.
struct Shape {
    kinds: Vec<Kind>,
    /// Each group: its members (sources' places in the order written).
    groups: Vec<Vec<usize>>,
    /// The groups of each `LEFT` and `RIGHT` join, by its place.
    made_by: Vec<Option<usize>>,
}

impl Shape {
    fn of(kinds: &[Kind]) -> Shape {
        let mut groups = Vec::new();
        let mut made_by = vec![None; kinds.len()];
        for (w, kind) in kinds.iter().enumerate() {
            match kind {
                Kind::Left => {
                    made_by[w] = Some(groups.len());
                    groups.push(vec![w]);
                }
                Kind::Right => {
                    made_by[w] = Some(groups.len());
                    groups.push((0..w).collect());
                }
                _ => {}
            }
        }
        Shape {
            kinds: kinds.to_vec(),
            groups,
            made_by,
        }
    }

    /// The segments of the loops: each a run (`true`) or an outer join's table.
    fn segments(&self) -> Vec<(bool, Vec<usize>)> {
        let mut segments: Vec<(bool, Vec<usize>)> = Vec::new();
        let mut open = false;
        for (w, kind) in self.kinds.iter().enumerate() {
            match kind {
                Kind::Left => {
                    segments.push((false, vec![w]));
                    open = false;
                }
                Kind::Right => {
                    segments.insert(0, (false, vec![w]));
                    open = false;
                }
                _ => {
                    match segments.last_mut() {
                        Some((true, run)) if open => run.push(w),
                        _ => segments.push((true, vec![w])),
                    }
                    open = true;
                }
            }
        }
        segments
    }

    /// A random order the runs allow.
    fn random_order(&self, g: &mut Gen) -> Vec<usize> {
        self.random_order_in(&self.segments(), g)
    }

    /// The segments of the second layout (`docs/sql-proofs-plan.md`, section 15), worked
    /// out again here, where it differs: each table of a run after a `LEFT` join's table,
    /// joined by `JOIN` or a comma and whose `ON` reads no column of that table (by
    /// `on_reads`, the sources each `ON` reads), put in the run before the `LEFT` join's
    /// table; none where a `RIGHT` join is written.
    fn crossed(&self, on_reads: &[Vec<usize>]) -> Option<Vec<(bool, Vec<usize>)>> {
        if self.kinds.contains(&Kind::Right) {
            return None;
        }
        let mut segments = self.segments();
        let mut changed = false;
        for i in 1..segments.len().saturating_sub(1) {
            if segments[i].0 || !segments[i - 1].0 || !segments[i + 1].0 {
                continue;
            }
            let t = segments[i].1[0];
            let (moved, kept): (Vec<usize>, Vec<usize>) =
                segments[i + 1].1.iter().partition(|&&m| {
                    matches!(self.kinds[m], Kind::Inner | Kind::Comma) && !on_reads[m].contains(&t)
                });
            if moved.is_empty() {
                continue;
            }
            changed = true;
            segments[i - 1].1.extend(moved);
            segments[i + 1].1 = kept;
        }
        segments.retain(|(run, members)| !*run || !members.is_empty());
        changed.then_some(segments)
    }

    /// A random order of `segments`, each run's tables in any order but that a `CROSS
    /// JOIN`'s table comes after its run's tables written before it.
    fn random_order_in(&self, segments: &[(bool, Vec<usize>)], g: &mut Gen) -> Vec<usize> {
        let mut order = Vec::new();
        for (_, members) in segments {
            let mut left = members.clone();
            while !left.is_empty() {
                let free: Vec<usize> = (0..left.len())
                    .filter(|&i| {
                        self.kinds[left[i]] != Kind::Cross || left.iter().all(|&m| m >= left[i])
                    })
                    .collect();
                let i = g.pick(&free);
                order.push(left.remove(i));
            }
        }
        order
    }

    /// Whether `order` is one the runs allow.
    fn allows(&self, order: &[usize]) -> bool {
        let mut at = 0;
        for (_, members) in self.segments() {
            let Some(part) = order.get(at..at + members.len()) else {
                return false;
            };
            let mut sorted = part.to_vec();
            sorted.sort_unstable();
            if sorted != members {
                return false;
            }
            for (i, &t) in part.iter().enumerate() {
                if self.kinds[t] == Kind::Cross
                    && members.iter().any(|&m| m < t && !part[..i].contains(&m))
                {
                    return false;
                }
            }
            at += members.len();
        }
        at == order.len()
    }

    /// The groups a conjunct of the `ON` of source `on` (or of the `WHERE`) is inside.
    fn inside(&self, on: Option<usize>) -> Vec<usize> {
        let Some(w) = on else {
            return Vec::new();
        };
        let mut inside: Vec<usize> = self.made_by[w].into_iter().collect();
        for (v, kind) in self.kinds.iter().enumerate() {
            if v > w && *kind == Kind::Right {
                inside.push(self.made_by[v].expect("a RIGHT join makes a group"));
            }
        }
        inside
    }
}

/// Where the reference evaluates a conjunct.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    At(usize),
    Before(usize),
    After(usize),
}

/// The reference's run of a join in one order.
struct Reference<'a> {
    shape: &'a Shape,
    tables: &'a [Vec<Vec<Value>>],
    sources: &'a [usize],
    order: Vec<usize>,
    conjuncts: Vec<&'a E>,
    /// For each position: its own conjuncts and its joining ones.
    at: Vec<(Vec<usize>, Vec<usize>)>,
    /// Each group's positions, and the conjuncts before it and after it.
    span: Vec<(usize, usize)>,
    before: Vec<Vec<usize>>,
    after: Vec<Vec<usize>>,
    held: Vec<Option<Vec<Vec<Value>>>>,
    matched: Vec<bool>,
    row: Vec<Value>,
    out: Vec<Vec<Value>>,
    stop: Option<usize>,
}

impl<'a> Reference<'a> {
    fn new(
        shape: &'a Shape,
        tables: &'a [Vec<Vec<Value>>],
        sources: &'a [usize],
        conjuncts: Vec<(&'a E, Option<usize>)>,
        order: Vec<usize>,
    ) -> Self {
        let n = order.len();
        let mut position = vec![0; n];
        for (p, &w) in order.iter().enumerate() {
            position[w] = p;
        }
        let span: Vec<(usize, usize)> = (shape.groups.iter())
            .map(|g| {
                let ps: Vec<usize> = g.iter().map(|&m| position[m]).collect();
                (*ps.iter().min().unwrap(), *ps.iter().max().unwrap())
            })
            .collect();
        let mut at = vec![(Vec::new(), Vec::new()); n];
        let mut before = vec![Vec::new(); shape.groups.len()];
        let mut after = vec![Vec::new(); shape.groups.len()];
        for (i, (x, on)) in conjuncts.iter().enumerate() {
            let reads: Vec<usize> = {
                let mut r: Vec<usize> = x.fields().iter().map(|p| p / WIDTH).collect();
                r.sort_unstable();
                r.dedup();
                r
            };
            let inside = shape.inside(*on);
            // The latest point among the tables read: a table's own place, or, for a
            // table of groups the conjunct is not inside, the end of the largest.
            let mut latest: Option<(usize, usize, Option<usize>)> = None;
            for &r in &reads {
                let outside: Option<usize> = (0..shape.groups.len())
                    .filter(|g| shape.groups[*g].contains(&r) && !inside.contains(g))
                    .max_by_key(|g| shape.groups[*g].len());
                let point = match outside {
                    Some(g) => (span[g].1, shape.groups[g].len(), Some(g)),
                    None => (position[r], 0, None),
                };
                if latest.is_none_or(|l| (point.0, point.1) > (l.0, l.1)) {
                    latest = Some(point);
                }
            }
            let innermost = inside
                .iter()
                .copied()
                .min_by_key(|g| shape.groups[*g].len());
            let place = match (innermost, latest) {
                (Some(g), None) => Place::Before(g),
                (Some(g), Some(l)) if l.0 < span[g].0 => Place::Before(g),
                (None, None) => Place::At(0),
                (_, Some((_, _, Some(g)))) => Place::After(g),
                (_, Some((p, _, None))) => Place::At(p),
            };
            match place {
                Place::At(p) => {
                    if reads.iter().all(|&r| r == order[p]) {
                        at[p].0.push(i);
                    } else {
                        at[p].1.push(i);
                    }
                }
                Place::Before(g) => before[g].push(i),
                Place::After(g) => after[g].push(i),
            }
        }
        Self {
            shape,
            tables,
            sources,
            order,
            conjuncts: conjuncts.into_iter().map(|(x, _)| x).collect(),
            at,
            span,
            before,
            after,
            held: vec![None; n],
            matched: vec![false; shape.groups.len()],
            row: vec![Value::Null; n * WIDTH],
            out: Vec::new(),
            stop: None,
        }
    }

    /// Whether every conjunct of `list` is TRUE, as the layer tests a filter: each in
    /// turn, stopping at the first that is not TRUE (`model::keeps`).
    fn all(&self, list: &[usize]) -> Result<bool, Failure> {
        for &i in list {
            if truth(&model::eval(self.conjuncts[i], &self.row)?) != Some(true) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn place(&mut self, p: usize, row: &[Value]) {
        let start = self.order[p] * WIDTH;
        self.row[start..start + WIDTH].clone_from_slice(row);
    }

    /// The groups whose last table is at `p`, the inner first.
    fn ending(&self, p: usize) -> Vec<usize> {
        let mut list: Vec<usize> = (0..self.span.len())
            .filter(|&g| self.span[g].1 == p)
            .collect();
        list.sort_by_key(|&g| self.shape.groups[g].len());
        list
    }

    fn starting(&self, p: usize) -> Option<usize> {
        (0..self.span.len()).find(|&g| self.span[g].0 == p)
    }

    /// The loops from position `p`, an outer row in hand; whether the window is full.
    fn enter(&mut self, p: usize) -> Result<bool, Failure> {
        if let Some(g) = self.starting(p) {
            self.matched[g] = false;
            if !self.all(&self.before[g].clone())? {
                return self.nulls(g);
            }
        }
        let table = &self.tables[self.sources[self.order[p]]];
        let (own, joining) = self.at[p].clone();
        let rows: Vec<Vec<Value>> = if p == 0 {
            table.clone()
        } else {
            if self.held[p].is_none() {
                let mut held = Vec::new();
                for row in table {
                    self.place(p, row);
                    if self.all(&own)? {
                        held.push(row.clone());
                    }
                }
                self.held[p] = Some(held);
            }
            self.held[p].clone().unwrap()
        };
        'rows: for row in rows {
            self.place(p, &row);
            let keep = if p == 0 {
                self.all(&own)? && self.all(&joining)?
            } else {
                self.all(&joining)?
            };
            if !keep {
                continue;
            }
            for g in self.ending(p) {
                self.matched[g] = true;
                if !self.all(&self.after[g].clone())? {
                    continue 'rows;
                }
            }
            if self.descend(p + 1)? {
                return Ok(true);
            }
        }
        if let Some(g) = self.starting(p)
            && !self.matched[g]
        {
            return self.nulls(g);
        }
        Ok(false)
    }

    /// Group `g`'s NULLs, the conjuncts that wait for it and for the groups around it that
    /// end where it does, then the loops after it.
    fn nulls(&mut self, g: usize) -> Result<bool, Failure> {
        let (first, last) = self.span[g];
        for p in first..=last {
            let start = self.order[p] * WIDTH;
            for v in &mut self.row[start..start + WIDTH] {
                *v = Value::Null;
            }
        }
        let ending = self.ending(last);
        let from = ending.iter().position(|&h| h == g).unwrap();
        for &h in &ending[from..] {
            if h != g {
                self.matched[h] = true;
            }
            if !self.all(&self.after[h].clone())? {
                return Ok(false);
            }
        }
        self.descend(last + 1)
    }

    fn descend(&mut self, q: usize) -> Result<bool, Failure> {
        if q == self.order.len() {
            self.out.push(self.row.clone());
            return Ok(self.stop.is_some_and(|s| self.out.len() >= s));
        }
        self.enter(q)
    }
}

/// What the reference's loops give: the joined rows, and the loops' error if they fail
/// after giving those.
fn loops(
    shape: &Shape,
    tables: &[Vec<Vec<Value>>],
    j: &Join,
    order: &[usize],
    stop: Option<usize>,
) -> (Vec<Vec<Value>>, Option<Failure>) {
    let sources: Vec<usize> = j.sources.iter().map(|s| s.table).collect();
    // Each conjunct as the layer binds it: a nested `AND` merged as the parser merges it
    // and a row `=` split into its pairs (`model::filter_conjuncts`), each placed at its
    // own tables.
    let mut bound: Vec<(E, Option<usize>)> = Vec::new();
    for (w, s) in j.sources.iter().enumerate() {
        bound.extend(
            s.on.iter()
                .flat_map(model::filter_conjuncts)
                .map(|x| (x, Some(w))),
        );
    }
    bound.extend(
        j.filter
            .iter()
            .flat_map(model::filter_conjuncts)
            .map(|x| (x, None)),
    );
    let conjuncts: Vec<(&E, Option<usize>)> = bound.iter().map(|(x, w)| (x, *w)).collect();
    let mut reference = Reference::new(shape, tables, &sources, conjuncts, order.to_vec());
    reference.stop = stop;
    if stop == Some(0) {
        return (Vec::new(), None);
    }
    let failed = reference.enter(0).err();
    (reference.out, failed)
}

/// `FROM` folded from left to right, then the `WHERE`: the joined rows as a set.
fn fold(shape: &Shape, tables: &[Vec<Vec<Value>>], j: &Join) -> Result<Vec<Vec<Value>>, Failure> {
    let n = j.sources.len();
    let all = |row: &[Value], list: &[E]| -> Result<bool, Failure> {
        for x in list {
            if !model::keeps(&model::filter_conjuncts(x), row)? {
                return Ok(false);
            }
        }
        Ok(true)
    };
    let with = |row: &[Value], k: usize, values: Option<&Vec<Value>>| {
        let mut row = row.to_vec();
        for c in 0..WIDTH {
            row[k * WIDTH + c] = values.map_or(Value::Null, |v| v[c].clone());
        }
        row
    };
    let empty = vec![Value::Null; n * WIDTH];
    let mut rows: Vec<Vec<Value>> = tables[j.sources[0].table]
        .iter()
        .map(|t| with(&empty, 0, Some(t)))
        .collect();
    for (w, source) in j.sources.iter().enumerate().skip(1) {
        let table = &tables[source.table];
        let mut next = Vec::new();
        match shape.kinds[w] {
            Kind::Right => {
                for t in table {
                    let mut matched = false;
                    for r in &rows {
                        let row = with(r, w, Some(t));
                        if all(&row, &source.on)? {
                            next.push(row);
                            matched = true;
                        }
                    }
                    if !matched {
                        next.push(with(&empty, w, Some(t)));
                    }
                }
            }
            kind => {
                for r in &rows {
                    let mut matched = false;
                    for t in table {
                        let row = with(r, w, Some(t));
                        if all(&row, &source.on)? {
                            next.push(row);
                            matched = true;
                        }
                    }
                    if kind == Kind::Left && !matched {
                        next.push(with(r, w, None));
                    }
                }
            }
        }
        rows = next;
    }
    let mut kept = Vec::new();
    for row in rows {
        if all(&row, &j.filter)? {
            kept.push(row);
        }
    }
    Ok(kept)
}

/// The rows of a run, or its evaluation error; any other error fails the test.
fn result(run: Result<sql::ResultSet, Error>, text: &str) -> model::Rows {
    match run {
        Ok(result) => Ok(result.rows().to_vec()),
        Err(Error::Evaluation { what, span }) => Err((what, (span.start, span.end))),
        Err(err) => panic!("{text}: {err:?}"),
    }
}

/// The one-table query over `rows`, the joined rows, whose text is `text` with the table
/// `name`: a table of the joined row's columns, made, read and dropped.
fn over_rows(
    tx: &mut Tx<Sim>,
    n: usize,
    rows: &[Vec<Value>],
    name: &str,
    text: &str,
) -> model::Rows {
    let columns: Vec<Column> = (0..n)
        .flat_map(|k| {
            COLUMNS.iter().map(move |(c, ty, collation)| {
                let column = Column::new(format!("s{k}_{c}"), *ty);
                match collation {
                    Some(collation) => column.collate(*collation),
                    None => column,
                }
            })
        })
        .collect();
    let table = tx
        .create_table(&TableDef {
            name,
            columns: &columns,
            indexes: &[] as &[Index],
        })
        .unwrap();
    for row in rows {
        tx.insert(&table, row).unwrap();
    }
    let got = result(
        execute_written(tx, &sql::prepare(text).unwrap(), &Params::new()),
        text,
    );
    tx.drop_table(name).unwrap();
    got
}

/// The order of the loops of a join's plan, its sources' places in the order written.
fn loop_order(plan: &sql::Plan) -> Vec<usize> {
    match &plan.0 {
        Node::Join { steps, .. } => steps.iter().map(|s| s.start / WIDTH).collect(),
        other => panic!("not a join: {other:?}"),
    }
}

/// Whether a statement of this tail gives rows that do not rest on their order (section
/// 17, check 3): no window; and of the groupings, those that show only keys, `count`, an
/// INTEGER `sum`, `min` and `max`, none of the `nocase` column `n`, whose spelling a group
/// shows from its first row, or under which two rows tie.
fn order_free(tail: &Tail) -> bool {
    let nocase = |x: &E| x.field_column() == Some(4);
    match tail {
        Tail::None | Tail::Order(_, None) => true,
        Tail::Grouped {
            keys,
            aggs,
            window: None,
            ..
        } => {
            keys.iter().all(|k| !nocase(k))
                && aggs.iter().all(|a| match (a.f, &a.arg) {
                    ("count", _) => true,
                    ("sum", Some(x)) => x.field_column() == Some(1),
                    ("min" | "max", Some(x)) => !nocase(x),
                    _ => false,
                })
        }
        _ => false,
    }
}

/// `rows` sorted, for a comparison of sets.
fn sorted(mut rows: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    rows.sort_by_key(|r| format!("{r:?}"));
    rows
}

/// What the checks saw.
#[derive(Debug, Default)]
struct Seen {
    kinds: BTreeMap<String, usize>,
    ran: usize,
    rows: usize,
    failed: usize,
    lookups: usize,
    fills: usize,
    other_reads: usize,
    chosen_against_written: usize,
    /// Of those, the statements whose order chosen was not the order written.
    chosen_differed: usize,
    folded: usize,
    folded_grouped: usize,
    grouped: usize,
    tails: usize,
    /// Of the lookups, those of a statement with a row form.
    row_lookups: usize,
    /// Statements a condition was inferred in (`docs/sql-conditions-plan.md`, section 8),
    /// their reads chosen, and of those the ones with an outer join.
    inferred: usize,
    inferred_outer: usize,
    /// Plans an outer join was made inner in (`docs/sql-proofs-plan.md`, section 13); and
    /// those the fifth check held. Its tables have no key that is NOT NULL, so no `LEFT`
    /// join is dropped, and a `WHERE` is lent rarely: `proof_oracle` holds both.
    made_inner: usize,
    proved_against_written: usize,
    /// Plans of the fifth check held to run where the reference ran: the loops as
    /// written; the reference's order given, and of those, the ones where a `RIGHT` join
    /// was made inner (no `LEFT` join beside it).
    as_written: usize,
    reference_order: usize,
    reference_order_right: usize,
    /// Statements whose order of checks 1 and 2 only the second layout allows.
    crossed: usize,
    /// Plans of the fifth check a subquery in `FROM` was merged in; and of the second, a
    /// condition was carried into.
    merged: usize,
    carried: usize,
    /// Plans of check 6 a range was counted in; statements of it whose second candidate's
    /// plan differed from the first's; and its plans held against the order written.
    counted: usize,
    two_candidates: usize,
    counted_against_written: usize,
    /// Statements planned again after `ANALYZE` against the order written
    /// (`docs/sql-statistics-plan.md`, section 12), and those whose plan read a table's
    /// rows from its statistics.
    analysed_against_written: usize,
    analysed_met: usize,
    /// Runs held against the order written planned with no section of
    /// `docs/sql-heuristics-plan.md` on, and as chosen at the factor of the table's length
    /// (its section 13).
    untuned: usize,
    measured: usize,
}

/// The reads of check 2: lookups and the reads chosen, at three factors and three
/// budgets.
const READS: [Reads; 2] = [Reads::Lookups, Reads::Chosen];
const FACTORS: [u64; 3] = [0, WALK_FACTOR, u64::MAX];
const BUDGETS: [u64; 3] = [0, 300, HOLD_BYTES];

fn tables_of(tx: &mut Tx<Sim>, rng: &mut Rng, ids_not_null: bool) -> Vec<Vec<Vec<Value>>> {
    let columns: Vec<Column> = COLUMNS
        .iter()
        .map(|(name, ty, collation)| match collation {
            Some(c) => Column::new(*name, *ty).collate(*c),
            None => Column::new(*name, *ty),
        })
        .map(|c| match ids_not_null && c.name() == "id" {
            true => c.not_null(),
            false => c,
        })
        .collect();
    let mut all = Vec::new();
    for (i, name) in TABLES.iter().enumerate() {
        // `oracle`'s indexes, their names made the table's: an index's name is the
        // database's.
        let ix: Vec<Index> = if i < 3 {
            (indexes().iter())
                .map(|ix| {
                    let columns: Vec<&str> = ix.columns().iter().map(String::as_str).collect();
                    let made = Index::new(format!("{name}_{}", ix.name()), &columns);
                    if ix.is_unique() { made.unique() } else { made }
                })
                .collect()
        } else {
            Vec::new()
        };
        let table: Table = tx
            .create_table(&TableDef {
                name,
                columns: &columns,
                indexes: &ix,
            })
            .unwrap();
        let rows = model::rows(rng, ROWS);
        for row in &rows {
            tx.insert(&table, row).unwrap();
        }
        all.push(rows);
    }
    all
}

#[test]
fn a_join_gives_what_its_reference_gives() {
    let mut facts = Facts::default();
    let (_c, _magoi, db) = setup_tables("sql_join_oracle");
    let mut rng = Rng::new(707);
    let mut extra = Rng::new(707 ^ 0x5eed);
    let mut tx = db.begin().unwrap();
    let tables = tables_of(&mut tx, &mut rng, false);
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    let mut with_statistics = analysed(&db);
    let mut share = Rng::new(ANALYSED_SEED);
    // A share planned with a subquery made a join, drawn apart
    // (`docs/sql-subquery-joins-plan.md`, section 18), and those a rule fired on.
    let mut joined_share = Rng::new(SUBJOINED_SEED);
    let (mut subjoined_ran, mut subjoined_met) = (0, 0);
    let as_chosen = Choices::default();
    let untuned = Choices {
        tuning: Some(Tuning::NONE),
        ..Choices::default()
    };
    let mut seen = Seen::default();
    for round in 0..700 {
        let mut g = Gen { rng: &mut rng };
        let mut j = random_join(&mut g);
        with_equalities(&mut extra, &mut j);
        // A share of sources written as subqueries in `FROM`, by the second generator, so
        // that the statements drawn before are drawn as they were.
        for source in &mut j.sources {
            source.derived = extra.one_in(4);
        }
        let n = j.sources.len();
        let kinds: Vec<Kind> = j.sources.iter().map(|s| s.kind).collect();
        for kind in &kinds[1..] {
            *seen.kinds.entry(format!("{kind:?}")).or_default() += 1;
        }
        let shape = Shape::of(&kinds);
        let has_row = (j.sources.iter().flat_map(|s| &s.on))
            .chain(&j.filter)
            .any(|x| model::has_row(&mut x.clone()));
        // The join's text, and the one-table query's over the joined rows, its spans the
        // join's: the same select list and tail, `FROM` padded to the same length.
        let mut text = String::new();
        write_pre(&mut j, &mut text);
        let pre = text.len();
        write_from(&mut j, &mut text);
        let from_len = text.len() - pre;
        write_post(&mut j, &mut text);
        let name = format!("jr{round}");
        let mut flat = Join {
            sources: Vec::new(),
            filter: Vec::new(),
            items: j.items.clone(),
            tail: match &j.tail {
                Tail::None => Tail::None,
                Tail::Limit(o, c) => Tail::Limit(*o, *c),
                Tail::Order(keys, w) => Tail::Order(keys.clone(), *w),
                Tail::Grouped {
                    keys,
                    aggs,
                    having,
                    order,
                    window,
                } => Tail::Grouped {
                    keys: keys.clone(),
                    aggs: aggs
                        .iter()
                        .map(|a| Agg {
                            f: a.f,
                            arg: a.arg.clone(),
                        })
                        .collect(),
                    having: *having,
                    order: order.clone(),
                    window: *window,
                },
                Tail::Distinct { order, window } => Tail::Distinct {
                    order: order.clone(),
                    window: *window,
                },
            },
        };
        let rename = |x: &mut E| x.rename(&|t| t.replacen('.', "_", 1));
        flat.items.iter_mut().for_each(rename);
        match &mut flat.tail {
            Tail::Order(keys, _) => keys.iter_mut().for_each(|(k, _)| rename(k)),
            Tail::Grouped { keys, aggs, .. } => {
                keys.iter_mut().for_each(rename);
                aggs.iter_mut()
                    .filter_map(|a| a.arg.as_mut())
                    .for_each(rename);
            }
            _ => {}
        }
        let mut flat_text = String::new();
        write_pre(&mut flat, &mut flat_text);
        let from = format!(" FROM {name}");
        flat_text.push_str(&format!("{from:<from_len$}"));
        write_post(&mut flat, &mut flat_text);
        // Check 1: a random order, every table held, against its reference; two times in
        // three, where the second layout differs, an order of it, drawn by `extra` so that
        // the statements drawn before are drawn as they were.
        let order = shape.random_order(&mut g);
        let on_reads: Vec<Vec<usize>> = (j.sources.iter())
            .map(|s| {
                let mut reads: Vec<usize> = (s.on.iter())
                    .flat_map(|x| x.fields())
                    .map(|p| p / WIDTH)
                    .collect();
                reads.sort_unstable();
                reads.dedup();
                reads
            })
            .collect();
        let order = match shape.crossed(&on_reads) {
            Some(segments) if extra.below(3) > 0 => {
                seen.crossed += 1;
                shape.random_order_in(&segments, &mut Gen { rng: &mut extra })
            }
            _ => order,
        };
        // `LIMIT 0` reads nothing; a `LIMIT` alone stops the loops once it is full.
        let stop = match &j.tail {
            Tail::Limit(_, 0)
            | Tail::Order(_, Some((_, 0)))
            | Tail::Grouped {
                window: Some((_, 0)),
                ..
            }
            | Tail::Distinct {
                window: Some((_, 0)),
                ..
            } => Some(0),
            Tail::Limit(offset, count) => Some((offset + count) as usize),
            _ => None,
        };
        let (rows, failed) = loops(&shape, &tables, &j, &order, stop);
        let want_rows = over_rows(&mut tx, n, &rows, &name, &flat_text);
        let held = written(&Choices {
            order: LoopOrder::Given(order.clone()),
            reads: Reads::Held,
            lengths: None,
            ..Default::default()
        });
        let prepared = sql::prepare(&text).unwrap();
        let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &held).unwrap();
        super::support::check_text(&plan);
        if let Node::Join { fills, .. } = &plan.0 {
            seen.fills += usize::from(!fills.is_empty());
        }
        let got = result(run_both(&mut tx, plan, 0, u64::MAX), &text);
        if let Ok(rows) = &got {
            check_known(&tx, &text, rows, true, &mut facts);
        }
        match (&failed, &j.tail) {
            (None, _) => assert_eq!(got, want_rows, "{text}\n{order:?}"),
            (Some(f), Tail::None) => {
                let want = match want_rows {
                    Err(output) => output,
                    Ok(_) => *f,
                };
                assert_eq!(got, Err(want), "{text}\n{order:?}");
            }
            (Some(f), Tail::Limit(..)) => assert_eq!(got, Err(*f), "{text}\n{order:?}"),
            (Some(f), _) => {
                let mut could: Vec<Failure> = vec![*f];
                for x in tail_expressions(&j) {
                    for row in &rows {
                        if let Err(failure) = model::eval(x, row) {
                            could.push(failure);
                        }
                    }
                }
                match &got {
                    Err(e) => assert!(
                        could.contains(e),
                        "{text}\n{order:?}: {e:?} not in {could:?}"
                    ),
                    Ok(_) => panic!("{text}\n{order:?}: rows where the loops fail with {f:?}"),
                }
            }
        }
        match &j.tail {
            Tail::None => {}
            Tail::Grouped { .. } | Tail::Distinct { .. } => seen.grouped += 1,
            _ => seen.tails += 1,
        }
        match &got {
            Ok(r) => {
                seen.ran += 1;
                seen.rows += r.len();
            }
            Err(_) => seen.failed += 1,
        }
        // Check 2: the same order, other reads, against check 1 wherever it runs.
        if got.is_ok() {
            for reads in READS {
                let choices = Choices {
                    order: LoopOrder::Given(order.clone()),
                    reads,
                    lengths: None,
                    ..Default::default()
                };
                note::rules();
                let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &choices).unwrap();
                let fired = note::rules();
                // A condition carried into a subquery in `FROM` changes the order its rows
                // come in (`docs/sql-from-merge-plan.md`, section 13): then the rows as a
                // set, for a statement whose rows do not rest on their order.
                let carried = fired[Rule::Carried as usize] > 0;
                seen.carried += usize::from(carried);
                if reads == Reads::Chosen && fired[Rule::Inferred as usize] > 0 {
                    seen.inferred += 1;
                    seen.inferred_outer +=
                        usize::from(kinds.iter().any(|k| matches!(k, Kind::Left | Kind::Right)));
                }
                super::support::check_text(&plan);
                if let Node::Join { steps, .. } = &plan.0
                    && steps
                        .iter()
                        .any(|s| matches!(s.read, Reading::Lookup { .. }))
                {
                    seen.lookups += 1;
                    seen.row_lookups += usize::from(has_row);
                }
                for factor in FACTORS {
                    for budget in BUDGETS {
                        let plan = sql::Plan(plan.0.clone(), crate::sql::plan::Explain::No);
                        let other = result(run_both(&mut tx, plan, factor, budget), &text);
                        let what = format!("{text}\n{order:?} {reads:?} {factor} {budget}");
                        match (&other, &got) {
                            (Ok(a), Ok(b)) if carried => {
                                if order_free(&j.tail) {
                                    assert_eq!(sorted(a.clone()), sorted(b.clone()), "{what}");
                                }
                            }
                            _ => assert_eq!(other, got, "{what}"),
                        }
                        seen.other_reads += 1;
                    }
                }
            }
        }
        // Check 3: the order chosen, under random lengths so that it often differs from
        // the order written, against the order written, both held, wherever both run, for
        // a statement whose rows do not rest on their order.
        if order_free(&j.tail) {
            let lengths: Vec<u64> = (0..n)
                .map(|_| g.pick(&[1, 3, 30, 1_000, 100_000, 10_000_000]))
                .collect();
            let run = |tx: &mut Tx<Sim>, order: LoopOrder, lengths: Option<Vec<u64>>| {
                let choices = Choices {
                    order,
                    reads: Reads::Held,
                    lengths,
                    ..Default::default()
                };
                let plan = sql::create_plan_with(tx, &prepared, &Params::new(), &choices).unwrap();
                super::support::check_text(&plan);
                let order = loop_order(&plan);
                let got = result(run_both(tx, plan, WALK_FACTOR, HOLD_BYTES), &text);
                (order, got)
            };
            let (chosen_order, chosen) = run(&mut tx, LoopOrder::Chosen, Some(lengths.clone()));
            let (written_order, written) = run(&mut tx, LoopOrder::Written, None);
            // Check 5: the statement as the planner chooses it, the proofs on, its lengths
            // read (so that a `LEFT` join can be dropped) and random, wherever both run;
            // with the loops as written, which runs wherever the reference runs
            // (`docs/sql-proofs-plan.md`, section 17), but where a `RIGHT` join was made
            // inner: the reference reads its table first, the inner join's written layout
            // after the tables before it, a new order of loops; and in the reference's
            // own order of loops, given, which runs wherever the reference runs.
            for (order, lengths) in [
                (LoopOrder::Chosen, None),
                (LoopOrder::Chosen, Some(lengths)),
                (LoopOrder::Written, None),
                (LoopOrder::Given(written_order.clone()), None),
            ] {
                let choices = Choices {
                    order: order.clone(),
                    lengths,
                    ..Default::default()
                };
                note::rules();
                let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &choices).unwrap();
                let fired = note::rules();
                super::support::check_text(&plan);
                let inner = fired[Rule::Inner as usize] > 0;
                seen.made_inner += usize::from(inner);
                seen.merged += usize::from(fired[Rule::FromMerged as usize] > 0);
                let right = inner && kinds.iter().any(|k| matches!(k, Kind::Right));
                let as_written = match &order {
                    LoopOrder::Written => !right,
                    LoopOrder::Given(_) => true,
                    LoopOrder::Chosen => false,
                };
                if written.is_ok() {
                    match &order {
                        LoopOrder::Written => seen.as_written += usize::from(as_written),
                        LoopOrder::Given(_) => {
                            seen.reference_order += 1;
                            // A `RIGHT` join the outer join made inner: no `LEFT` one.
                            seen.reference_order_right += usize::from(
                                right && !kinds.iter().any(|k| matches!(k, Kind::Left)),
                            );
                        }
                        LoopOrder::Chosen => {}
                    }
                }
                let proved = result(run_both(&mut tx, plan, WALK_FACTOR, HOLD_BYTES), &text);
                match (&proved, &written) {
                    (Ok(a), Ok(b)) => {
                        assert_eq!(sorted(a.clone()), sorted(b.clone()), "{text}: the proofs");
                        seen.proved_against_written += 1;
                    }
                    (Err(e), Ok(_)) if as_written => {
                        panic!("{text}: the proofs as written fail where the reference runs: {e:?}")
                    }
                    _ => {}
                }
            }
            // As chosen at the other two factors and at the factor of the table's length, and
            // with no section of `docs/sql-heuristics-plan.md` on at three factors (its section
            // 13): against the order written, as check 5 holds the loops chosen.
            for (choices, factor) in [
                (&as_chosen, Factor::Fixed(0)),
                (&as_chosen, Factor::Fixed(u64::MAX)),
                (&as_chosen, Factor::Measured),
                (&untuned, Factor::Fixed(0)),
                (&untuned, Factor::Fixed(WALK_FACTOR)),
                (&untuned, Factor::Fixed(u64::MAX)),
            ] {
                let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), choices).unwrap();
                super::support::check_text(&plan);
                let got = result(run_both(&mut tx, plan, factor, HOLD_BYTES), &text);
                if let (Ok(a), Ok(b)) = (&got, &written) {
                    let tuning = choices.tuning;
                    assert_eq!(
                        sorted(a.clone()),
                        sorted(b.clone()),
                        "{text}: {tuning:?} at {factor:?}"
                    );
                    seen.untuned += usize::from(tuning.is_some());
                    seen.measured += usize::from(factor == Factor::Measured);
                }
            }
            // Check 6 (`docs/sql-counts-plan.md`, section 12): every other statement planned
            // with its tables' ranges counted whatever their length, each table's read
            // picked by cost and then as each of its first four candidates, against the
            // order written, wherever both run. `join::read` asserts of each plan that each
            // table's read is the one the estimate costed.
            if round % 2 == 0 {
                let mut plans: Vec<String> = Vec::new();
                for pick in [
                    Pick::Chosen,
                    Pick::Nth(0),
                    Pick::Nth(1),
                    Pick::Nth(2),
                    Pick::Nth(3),
                ] {
                    let choices = Choices {
                        counts: Some(Counts::Always),
                        pick: Some(pick),
                        ..Default::default()
                    };
                    note::counts();
                    let plan =
                        sql::create_plan_with(&tx, &prepared, &Params::new(), &choices).unwrap();
                    seen.counted += usize::from(note::counts() > 0);
                    super::support::check_text(&plan);
                    plans.push(format!("{:?}", plan.0));
                    let got = result(run_both(&mut tx, plan, WALK_FACTOR, HOLD_BYTES), &text);
                    if let (Ok(a), Ok(b)) = (&got, &written) {
                        assert_eq!(sorted(a.clone()), sorted(b.clone()), "{text}: {pick:?}");
                        seen.counted_against_written += 1;
                    }
                }
                seen.two_candidates += usize::from(plans[1] != plans[2]);
            }
            // A share planned again after `ANALYZE`, as chosen, against the order written.
            if share.one_in(3) {
                note::analysed_reads();
                let atx = &mut with_statistics;
                let plan = sql::create_plan(atx, &prepared, &Params::new()).unwrap();
                seen.analysed_met += usize::from(note::analysed_reads() > 0);
                super::support::check_text(&plan);
                let got = result(run_both(atx, plan, WALK_FACTOR, HOLD_BYTES), &text);
                if let (Ok(a), Ok(b)) = (&got, &written) {
                    assert_eq!(sorted(a.clone()), sorted(b.clone()), "{text}: analysed");
                    seen.analysed_against_written += 1;
                }
            }
            // A share with a correlated `EXISTS` on the first source's `i`, made a join: the
            // reference's rows on the same text, as a set; none with a window, whose rows
            // follow the loops.
            if joined_share.one_in(3) && !text.contains(" LIMIT ") {
                let exists = "EXISTS (SELECT 1 FROM ix x WHERE x.i = s0.i)";
                subjoined_met += usize::from(subjoined_share(&mut tx, &text, exists, false, None));
                subjoined_ran += 1;
            }
            if let (Ok(a), Ok(b)) = (&chosen, &written) {
                assert_eq!(
                    sorted(a.clone()),
                    sorted(b.clone()),
                    "{text}: {chosen_order:?}"
                );
                seen.chosen_against_written += 1;
                if chosen_order != written_order {
                    seen.chosen_differed += 1;
                }
            }
            // The fold, where nothing fails: for a grouping, the one-table query over the
            // folded rows.
            if let (Ok(folded), Ok(b)) = (fold(&shape, &tables, &j), &written) {
                let made: Result<Vec<Vec<Value>>, Failure> = match &j.tail {
                    Tail::Grouped { .. } => over_rows(&mut tx, n, &folded, &name, &flat_text),
                    _ => folded
                        .iter()
                        .map(|row| j.items.iter().map(|x| model::eval(x, row)).collect())
                        .collect(),
                };
                if let Ok(made) = made {
                    assert_eq!(sorted(made), sorted(b.clone()), "{text}: the fold");
                    seen.folded += 1;
                    if matches!(j.tail, Tail::Grouped { .. }) {
                        seen.folded_grouped += 1;
                    }
                }
            }
        }
        // Check 4: every order chosen, under random lengths, is one the runs allow, stage
        // 1's rewrites alone. With the proofs the layout is another (an outer join made
        // inner, a table dropped, the second layout), which this test does not work out:
        // check 5 holds the orders they choose by their rows.
        let lengths: Vec<u64> = (0..n)
            .map(|_| g.pick(&[0, 1, 10, 1_000, 100_000]))
            .collect();
        let choices = Choices {
            order: LoopOrder::Chosen,
            reads: Reads::Chosen,
            lengths: Some(lengths),
            rewrites: Rewrites::Conditions,
            ..Choices::default()
        };
        let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &choices).unwrap();
        super::support::check_text(&plan);
        let chosen = loop_order(&plan);
        assert!(shape.allows(&chosen), "{text}: {chosen:?}");
    }
    let both = both();
    eprintln!("join_oracle, handed on: {both:?}");
    assert!(both.handed_on > 0, "{both:?}");
    eprintln!("join_oracle: {seen:?}");
    eprintln!("join_oracle: {subjoined_ran} planned with joins, {subjoined_met} made one");
    assert!(
        subjoined_met > 50,
        "{subjoined_ran} planned with joins, {subjoined_met} made one"
    );
    assert!(
        seen.kinds.len() == 5 && seen.kinds.values().all(|&k| k > 50),
        "{seen:?}"
    );
    assert!(
        seen.ran > 250 && seen.rows > 1_000 && seen.failed > 20,
        "{seen:?}"
    );
    assert!(seen.lookups > 100 && seen.fills > 100, "{seen:?}");
    assert!(
        seen.chosen_against_written > 100 && seen.folded > 100,
        "{seen:?}"
    );
    assert!(
        seen.chosen_differed > 40 && seen.folded_grouped > 20,
        "{seen:?}"
    );
    assert!(seen.grouped > 50 && seen.tails > 50, "{seen:?}");
    assert!(seen.row_lookups > 40, "{seen:?}");
    assert!(seen.inferred > 100 && seen.inferred_outer > 50, "{seen:?}");
    assert!(
        seen.made_inner > 50
            && seen.proved_against_written > 200
            && seen.as_written > 100
            && seen.reference_order > 200
            && seen.reference_order_right > 10
            && seen.crossed > 10
            && seen.merged > 100,
        "{seen:?}"
    );
    assert!(
        seen.counted > 300 && seen.two_candidates > 25 && seen.counted_against_written > 500,
        "{seen:?}"
    );
    assert!(
        seen.analysed_against_written > 50 && seen.analysed_met > 30,
        "{seen:?}"
    );
    assert!(seen.untuned > 0 && seen.measured > 0, "{seen:?}");
    facts.require("join_oracle", &["not null", "unique", "one row", "order"]);
}

/// The sixth check (`docs/sql-ordered-reads-plan.md`, section 17): a join with keys and a
/// window read in its keys' order, each way the keys allow forced (the margin off, the
/// first, second and third way), at three factors and with the one-row budget, so that
/// every fallback is read, against the reference of the order written (every table scanned
/// and held) by `order_oracle`'s rule of ties: the window's rows have the reference's keys
/// place by place, and a row that ties with none outside the window is among them. Its
/// generator, its own, draws keys on an index's first columns of the first source written,
/// one time in three the first through an equality in the `WHERE` from another source, one
/// time in four a key on any column after them; and one time in four a conjunct that holds
/// a subquery. A third generator draws, one time in three, keys past a unique column (a
/// chain, section 7): the first source's `id`, NOT NULL in this check's tables, then a
/// later source's column after the first of one of its indexes, that first column equal to
/// the first source's. Its items begin with the keys, so that each row carries its keys'
/// values.
#[test]
fn a_join_in_its_keys_order_gives_what_its_reference_gives() {
    use crate::sql::plan::InOrder;
    use crate::sql::plan::ordering::WAY;
    use crate::test_support::reference_cmp;
    let (_c, _magoi, db) = setup_tables("sql_join_oracle_in_order");
    let mut rng = Rng::new(0x6f72_6465);
    let mut keys_rng = Rng::new(0x6b65_7973);
    let mut chain_rng = Rng::new(0x6368_6169);
    let mut tx = db.begin().unwrap();
    let tables = tables_of(&mut tx, &mut rng, true);
    drop(tables);
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    let forced = Choices {
        in_order: Some(InOrder {
            margin: false,
            ..InOrder::ALL
        }),
        ..Choices::default()
    };
    let reference = Choices {
        order: LoopOrder::Written,
        reads: Reads::Held,
        ..Choices::default()
    };
    let (mut ran, mut in_order, mut fallbacks, mut same, mut ties) = (0, 0, 0, 0, 0);
    let (mut other_ways, mut chains) = (0, 0);
    let mut ways: BTreeMap<String, usize> = BTreeMap::new();
    let columns = |ix: &Index| -> Vec<usize> {
        (ix.columns().iter())
            .map(|c| COLUMNS.iter().position(|(n, ..)| n == c).expect("a column"))
            .collect()
    };
    for _ in 0..400 {
        let mut g = Gen { rng: &mut rng };
        let mut j = random_join(&mut g);
        let n = j.sources.len();
        let k = &mut keys_rng;
        // The keys: a prefix of an index's columns on the first source, one direction.
        let all = indexes();
        let ix = &all[k.below(all.len() as u64) as usize];
        let on = columns(ix);
        let prefix = 1 + k.below(on.len() as u64) as usize;
        let descending = k.one_in(2);
        let mut keys: Vec<(E, bool)> = (on[..prefix].iter())
            .map(|&c| (field(0, c), descending))
            .collect();
        // Through a class: the first key written on another source's column, equal to the
        // first source's in the `WHERE`.
        if n > 1 && k.one_in(3) {
            let other = 1 + k.below(n as u64 - 1) as usize;
            let c = on[0];
            let equal = K::Cmp("=", Box::new(field(other, c)), Box::new(field(0, c)));
            j.filter.push(e(equal));
            keys[0].0 = field(other, c);
        }
        // Past a unique column (section 7), drawn apart: the first source's `id`, NOT NULL
        // and unique, then a later source's column after the first of one of its indexes,
        // that first column equal to the first source's in the `WHERE`.
        let c = &mut chain_rng;
        if n > 1 && c.one_in(3) {
            let other = 1 + c.below(n as u64 - 1) as usize;
            let wide: Vec<&Index> = all.iter().filter(|ix| ix.columns().len() > 1).collect();
            let y = columns(wide[c.below(wide.len() as u64) as usize]);
            let equal = K::Cmp("=", Box::new(field(other, y[0])), Box::new(field(0, y[0])));
            j.filter.push(e(equal));
            keys = vec![
                (field(0, 0), c.one_in(2)),
                (field(other, y[1]), c.one_in(2)),
            ];
        }
        if k.one_in(4) {
            let source = k.below(n as u64) as usize;
            let c = k.below(WIDTH as u64) as usize;
            keys.push((field(source, c), k.one_in(2)));
        }
        let subquery = k.one_in(4);
        let window = (k.below(3), 1 + k.below(5));
        let nocase: Vec<bool> = (keys.iter())
            .map(|(x, _)| model::key_collation(x) == "nocase")
            .collect();
        j.items = (keys.iter().map(|(x, _)| x.clone()))
            .chain((0..n).map(|s| field(s, 0)))
            .collect();
        j.tail = Tail::Order(keys.clone(), Some(window));
        let mut text = String::new();
        write_pre(&mut j, &mut text);
        write_from(&mut j, &mut text);
        if subquery {
            let joiner = if j.filter.is_empty() {
                " WHERE "
            } else {
                " AND "
            };
            text.push_str(joiner);
            text.push_str("EXISTS (SELECT 1 FROM ix x WHERE x.i = s0.i)");
        }
        let body = text.clone();
        write_post(&mut j, &mut text);
        j.tail = Tail::Order(keys.clone(), None);
        let mut whole = body;
        write_post(&mut j, &mut whole);
        // The reference: every row in the keys' order, ties in the written loops' order.
        let full = sql::prepare(&whole).unwrap();
        let plan = sql::create_plan_with(&tx, &full, &Params::new(), &reference).unwrap();
        let Ok(full) = result(exec::run_held(&mut tx, plan, 0, u64::MAX), &whole) else {
            continue;
        };
        let (offset, count) = (window.0 as usize, window.1 as usize);
        let wanted: Vec<&Vec<Value>> = full.iter().skip(offset).take(count).collect();
        let compare = |a: &[Value], b: &[Value]| {
            for (i, (x, y)) in a.iter().zip(b).enumerate().take(keys.len()) {
                let o = reference_cmp(nocase[i], x, y);
                let o = if keys[i].1 { o.reverse() } else { o };
                if o.is_ne() {
                    return o;
                }
            }
            std::cmp::Ordering::Equal
        };
        let prepared = sql::prepare(&text).unwrap();
        let mut first_way = String::new();
        for way in 0..3 {
            WAY.set(Some(way));
            let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &forced);
            WAY.set(None);
            let plan = plan.unwrap();
            super::support::check_text(&plan);
            let debug = format!("{:?}", plan.0);
            let held = debug.contains("keys_held: Some");
            in_order += usize::from(held && way == 0);
            if let Node::Join { steps, .. } = &plan.0 {
                chains += usize::from(steps.iter().any(|s| {
                    matches!(
                        s.read,
                        Reading::Lookup {
                            ids: crate::sql::plan::Ids::InIndexOrder
                                | crate::sql::plan::Ids::InReverseOrder,
                            ..
                        }
                    )
                }));
            }
            same += usize::from(held && way == 0 && debug.contains("fallback: Same"));
            if held
                && let Node::Join { steps, .. } = &plan.0
                && let Reading::Held {
                    access: crate::sql::plan::Access::Index { index, .. },
                    ..
                } = &steps[0].read
            {
                *ways.entry(index.clone()).or_default() += 1;
                if way == 0 {
                    first_way = index.clone();
                } else if *index != first_way {
                    other_ways += 1;
                }
            }
            for (factor, one_row) in [
                (0, false),
                (WALK_FACTOR, false),
                (u64::MAX, false),
                (0, true),
            ] {
                let plan = sql::Plan(plan.0.clone(), crate::sql::plan::Explain::No);
                let was = exec::order::budget::set(one_row);
                let got = result(exec::run_held(&mut tx, plan, factor, HOLD_BYTES), &text);
                exec::order::budget::set(was);
                let Ok(got) = got else {
                    continue;
                };
                ran += 1;
                fallbacks += usize::from(held && one_row);
                let what = format!("{text}\nway {way} at {factor}, one row {one_row}");
                assert_eq!(got.len(), wanted.len(), "{what}\n{got:?}\n{wanted:?}");
                for (place, (a, b)) in got.iter().zip(&wanted).enumerate() {
                    assert!(compare(a, b).is_eq(), "{what}: {a:?} at {place}, not {b:?}");
                }
                for row in &wanted {
                    let outside = (full.iter().enumerate())
                        .filter(|(i, _)| *i < offset || *i >= offset + count)
                        .any(|(_, o)| compare(o, row).is_eq());
                    if outside {
                        ties += 1;
                    } else {
                        assert!(got.contains(row), "{what}: {row:?} left out\n{got:?}");
                    }
                }
            }
        }
    }
    eprintln!(
        "join_oracle in order: {ran} ran, {in_order} read in order ({same} falling back on \
         the same loops), {other_ways} by a second or third way, {chains} plans with a \
         chain, {fallbacks} fallbacks read, {ties} ties at the edge, through {ways:?}"
    );
    assert!(
        ran > 1_000 && in_order > 100 && fallbacks > 300,
        "{ran} {in_order} {fallbacks}"
    );
    assert!(
        same > 5 && ties > 50 && ways.len() > 10 && other_ways > 10 && chains > 30,
        "{same} {ties} {other_ways} {chains} {ways:?}"
    );
}

/// The seventh check (`docs/sql-new-reads-plan.md`, section 18): a join whose later tables
/// are held keyed, looked up through values known from the outer row, kept or batched, each
/// read forced (the new reads on, the margin off) and with each off, its loops as written
/// and its reads chosen or looked up wherever an index answers, at three factors and three
/// budgets of bytes and under the one-row budget, against the reference (every table
/// scanned and held, no key): the same rows in the same order wherever the reference runs.
/// Its generator, its own, draws over four tables of its own, small domains so that keys
/// match (one with an index on `i`, one on `(t, i)`, one with none, one empty): an equality
/// on a column with no index, on TEXT in `binary` and in `nocase`, between an INTEGER and a
/// REAL (no key), two at once, with NULLs on both sides; an expression and a correlated
/// scalar subquery as a value, and a value that fails (`+` at the edge of INTEGER); a `LIKE`
/// whose pattern is an outer column; and beside them conjuncts of one table, one that can
/// fail, and outer joins.
#[test]
fn a_keyed_join_gives_what_its_reference_gives() {
    use crate::sql::plan::NewReads;
    let (_c, _magoi, db) = setup_tables("sql_join_oracle_keyed");
    let mut rng = Rng::new(0x6b65_7965);
    let mut tx = db.begin().unwrap();
    let ints = ["NULL", "-1", "0", "1", "2", "9223372036854775807"];
    let reals = ["NULL", "0.0", "-0.0", "1.0", "2.0", "1.5"];
    let texts = ["NULL", "'a'", "'A'", "'b'", "'a%'", "''"];
    for (name, index) in [
        ("ka", Some("CREATE INDEX ka_i ON ka (i)")),
        ("kb", None),
        ("kc", Some("CREATE INDEX kc_t_i ON kc (t, i)")),
        ("ke", None),
    ] {
        run_text(
            &mut tx,
            &format!(
                "CREATE TABLE {name} (id INTEGER PRIMARY KEY, i INTEGER, r REAL, t TEXT, \
                 n TEXT COLLATE nocase)"
            ),
        );
        if let Some(index) = index {
            run_text(&mut tx, index);
        }
        if name == "ke" {
            continue;
        }
        let rows: Vec<String> = (1..=10)
            .map(|id| {
                let mut pick = |list: &[&'static str]| list[rng.below(list.len() as u64) as usize];
                let (i, r, t, n) = (pick(&ints), pick(&reals), pick(&texts), pick(&texts));
                format!("({id}, {i}, {r}, {t}, {n})")
            })
            .collect();
        run_text(
            &mut tx,
            &format!("INSERT INTO {name} VALUES {}", rows.join(", ")),
        );
    }
    let tables = ["ka", "kb", "kc", "ke"];
    // A joining conjunct of the source at `k` with one before it, `j`.
    let joining = |rng: &mut Rng, j: usize, k: usize| -> String {
        let (a, b) = (format!("s{j}"), format!("s{k}"));
        match rng.below(12) {
            0 | 1 => format!("{b}.i = {a}.i"),
            2 => format!("{b}.t = {a}.t"),
            3 => format!("{b}.n = {a}.n"),
            4 => format!("{b}.i = {a}.r"),
            5 => format!("{b}.i = {a}.i AND {b}.t = {a}.t"),
            6 => format!("{b}.i = {a}.i + 1"),
            7 => format!("{b}.i = {a}.i + 9223372036854775806"),
            8 => format!("{b}.i = (SELECT max(x.i) FROM ka x WHERE x.i < {a}.i)"),
            9 => format!("{b}.t LIKE {a}.t"),
            10 => format!("{a}.i = {b}.i AND {b}.r > 0.5"),
            _ => format!("{b}.n = {a}.t COLLATE nocase AND {b}.i IS NOT NULL"),
        }
    };
    let off = |f: fn(&mut NewReads)| {
        let mut reads = NewReads {
            margin: false,
            ..NewReads::ALL
        };
        f(&mut reads);
        reads
    };
    let forced: [NewReads; 5] = [
        off(|_| {}),
        off(|r| r.keyed = false),
        off(|r| r.values = false),
        off(|r| r.kept = false),
        off(|r| r.batched = false),
    ];
    let (mut ran, mut failed, mut keyed, mut compared) = (0, 0, 0, 0);
    let mut batched = 0;
    for _ in 0..300 {
        let n = 2 + rng.below(2) as usize;
        let items: Vec<String> = (0..n).map(|k| format!("s{k}.id, s{k}.i")).collect();
        let first = tables[rng.below(3) as usize];
        let mut text = format!("SELECT {} FROM {first} s0", items.join(", "));
        for k in 1..n {
            let table = tables[rng.below(4) as usize];
            let kind = match rng.below(4) {
                0 => "LEFT JOIN",
                _ => "JOIN",
            };
            let j = rng.below(k as u64) as usize;
            let mut on = joining(&mut rng, j, k);
            if rng.one_in(4) {
                on.push_str(&format!(" AND s{k}.r IS NOT NULL"));
            }
            text.push_str(&format!(" {kind} {table} s{k} ON {on}"));
        }
        match rng.below(4) {
            0 => text.push_str(" WHERE s0.i IS NOT NULL"),
            1 => text.push_str(&format!(" WHERE 10 / s{}.i > 0", n - 1)),
            _ => {}
        }
        let prepared = sql::prepare(&text).unwrap();
        let reference = Choices {
            order: LoopOrder::Written,
            reads: Reads::Held,
            ..Choices::default()
        };
        let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &reference).unwrap();
        super::support::check_text(&plan);
        let want = result(
            exec::run_held(&mut tx, plan, WALK_FACTOR, HOLD_BYTES),
            &text,
        );
        match &want {
            Ok(_) => ran += 1,
            Err(_) => failed += 1,
        }
        for reads in READS {
            for new_reads in forced {
                let choices = Choices {
                    order: LoopOrder::Written,
                    reads,
                    new_reads: Some(new_reads),
                    ..Choices::default()
                };
                let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &choices).unwrap();
                super::support::check_text(&plan);
                if let Node::Join { steps, .. } = &plan.0
                    && (steps.iter())
                        .any(|s| matches!(&s.read, Reading::Held { keyed: Some(_), .. }))
                {
                    keyed += 1;
                }
                if let Node::Join { steps, .. } = &plan.0
                    && (steps.iter()).any(
                        |s| matches!(&s.read, Reading::Lookup { looking, .. } if looking.batch),
                    )
                {
                    batched += 1;
                }
                let runs = (FACTORS.iter().flat_map(|&f| BUDGETS.map(|b| (f, b, false))))
                    .chain([(WALK_FACTOR, HOLD_BYTES, true)]);
                for (factor, budget, one_row) in runs {
                    let plan = sql::Plan(plan.0.clone(), crate::sql::plan::Explain::No);
                    let was = exec::order::budget::set(one_row);
                    let got = result(exec::run_held(&mut tx, plan, factor, budget), &text);
                    exec::order::budget::set(was);
                    if want.is_ok() {
                        let what = format!("{reads:?} {new_reads:?} {factor} {budget} {one_row}");
                        assert_eq!(got, want, "{text}\n{what}");
                        compared += 1;
                    }
                }
            }
        }
    }
    eprintln!(
        "join_oracle, keyed: {ran} ran, {failed} failed, {keyed} keyed, {batched} batched, \
         {compared} compared"
    );
    assert!(
        ran > 150 && failed > 20 && keyed > 300 && batched > 0,
        "{ran} {failed} {keyed} {batched}"
    );
}

/// Runs `text`, a statement of the test's setup.
fn run_text(tx: &mut Tx<Sim>, text: &str) {
    super::support::run(tx, text).unwrap_or_else(|e| panic!("{text}: {e:?}"));
}
