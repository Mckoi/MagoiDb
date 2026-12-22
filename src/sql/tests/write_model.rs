//! Random writes against a model (`docs/sql-writes-plan.md`, section 15, `write_model`):
//! a reference written apart, in memory, of one table's rows by their key `id` and of
//! its unique keys, compared by `reference_cmp`. Random `INSERT`s, `UPDATE`s and
//! `DELETE`s, their expressions from `model`'s generator, are run on the layer and on
//! the model. After each: the same rows changed, or the same kind of refusal (an
//! evaluation error, a NULL for `id`, a unique key held or taken twice, by index);
//! the table by a scan equal to the model's rows; and each index, read whole, in the
//! model's order. A refused statement leaves the model as it was, so the comparison is
//! also the check that a refusal changes nothing.
//!
//! Through an index fewer rows are read than by a scan, so where the model, which
//! evaluates every row, finds a `WHERE` that fails, the layer may instead write the
//! rows whose `WHERE` is TRUE, through an index (`docs/index-picking-plan.md`,
//! section 9): the model then takes that outcome.
//!
//! A filter's conjuncts are taken in the order written, as the model takes them, by one
//! statement in two; the other takes them in the default order, those that cannot fail
//! first (`docs/sql-filter-order-plan.md`, section 9), and is held to its section 3: where
//! the model's `WHERE` fails, it may write the rows whose `WHERE` is TRUE by a scan too, as
//! through an index. A statement is run once: a run changes the table.
//!
//! One `UPDATE` or `DELETE` in two has a tail, as `write_oracle` makes them
//! (`docs/sql-order-limit-plan.md`, section 12): the model takes the rows its
//! reference says, in row id order, which is the order of the model's rows.

use std::cmp::Ordering;

use super::model::{self, COLUMNS, E, Gen, K, e, write};
use super::oracle::random_where;
use super::support::{Sim, setup_tables, written};
use super::write_oracle::{Tail, taken, write_set};
use crate::model::tables::{self, Index, Table, Tx, Type, Value};
use crate::sql::exec;
use crate::sql::expr::list::VALUES_SEARCHED;
use crate::sql::plan::{Choices, FilterOrder};
use crate::sql::{self, Error, Params};
use crate::test_support::{Rng, reference_cmp};

/// What a statement did: the rows it changed, or how it was refused.
#[derive(Debug, Clone, PartialEq)]
enum Outcome {
    Changed(u64),
    /// An evaluation error.
    Evaluation,
    /// `tables`' refusal: `NotNull`, or `Duplicate` or `DuplicateRows` with the index.
    Refused(String),
}

/// The layer's outcome.
fn outcome_of(result: Result<sql::ResultSet, Error>, text: &str) -> Outcome {
    match result {
        Ok(result) => Outcome::Changed(result.rows_changed()),
        Err(Error::Evaluation { .. }) => Outcome::Evaluation,
        Err(Error::Db(crate::engine::Error::Model(inner))) => {
            match *inner.downcast::<tables::Error>().unwrap() {
                tables::Error::NotNull(column) => Outcome::Refused(format!("NotNull {column}")),
                tables::Error::Duplicate { index, .. } => {
                    Outcome::Refused(format!("Duplicate {index}"))
                }
                tables::Error::DuplicateRows { index, .. } => {
                    Outcome::Refused(format!("DuplicateRows {index}"))
                }
                err => panic!("{text}: {err:?}"),
            }
        }
        Err(err) => panic!("{text}: {err:?}"),
    }
}

/// A unique index, as the model holds it: its name and its columns' positions, each
/// with whether it is TEXT under `nocase`.
struct Unique {
    name: String,
    columns: Vec<(usize, bool)>,
}

impl Unique {
    fn key(&self, row: &[Value]) -> Vec<Value> {
        self.columns.iter().map(|&(p, _)| row[p].clone()).collect()
    }

    fn same(&self, a: &[Value], b: &[Value]) -> bool {
        !a.iter().chain(b).any(Value::is_null)
            && self
                .columns
                .iter()
                .zip(a.iter().zip(b))
                .all(|(&(_, nocase), (x, y))| reference_cmp(nocase, x, y) == Ordering::Equal)
    }
}

/// The table's columns and keys: `model`'s columns, `id` the primary key, `i` and `n`
/// unique, and two indexes that are not.
const CREATE: &str = "CREATE TABLE w (id INTEGER PRIMARY KEY, i INTEGER UNIQUE, r REAL, \
    t TEXT, n TEXT COLLATE nocase UNIQUE, b BLOB, o BOOLEAN)";
const INDEXES: [&str; 2] = [
    "CREATE INDEX w_r ON w (r)",
    "CREATE INDEX w_t_o ON w (t, o)",
];

/// The model's verdict on writing `batch`, each a row's old values (`None` for a row
/// inserted) and its new ones, over `rows`, the table before: `tables`' refusals in
/// its order, `NotNull` for every row first, then each unique index in the table's
/// order, a key another row keeps, then a key two rows take.
fn refusal(
    uniques: &[Unique],
    rows: &[Vec<Value>],
    batch: &[(Option<&Vec<Value>>, Vec<Value>)],
) -> Option<String> {
    if batch.iter().any(|(_, new)| new[0].is_null()) {
        return Some("NotNull id".to_string());
    }
    for ix in uniques {
        let moved: Vec<&(Option<&Vec<Value>>, Vec<Value>)> = batch
            .iter()
            .filter(|(old, new)| old.is_none_or(|old| ix.key(old) != ix.key(new)))
            .collect();
        let leaving: Vec<Vec<Value>> = moved
            .iter()
            .filter_map(|(old, _)| old.map(|old| ix.key(old)))
            .collect();
        for (_, new) in &moved {
            let key = ix.key(new);
            let held = rows.iter().any(|row| {
                ix.same(&ix.key(row), &key)
                    // A row of the tree that leaves its key: the tree holds each key
                    // once, so a moved row's old key matches only that row.
                    && !leaving.iter().any(|l| l == &ix.key(row))
            });
            if held {
                return Some(format!("Duplicate {}", ix.name));
            }
        }
        for (j, (_, b)) in moved.iter().enumerate() {
            if moved[..j]
                .iter()
                .any(|(_, a)| ix.same(&ix.key(a), &ix.key(b)))
            {
                return Some(format!("DuplicateRows {}", ix.name));
            }
        }
    }
    None
}

/// The rows by a scan, by their key, and every index's rows in its order, from the
/// layer; checked against `rows`, the model's.
fn check(tx: &Tx<Sim>, table: &Table, rows: &[Vec<Value>], context: &str) {
    let read: Vec<(u64, Vec<Value>)> = tx.rows(table, 0).unwrap().map(Result::unwrap).collect();
    let mut got: Vec<Vec<Value>> = read.iter().map(|(_, r)| r.clone()).collect();
    let mut want = rows.to_vec();
    let by_key = |a: &Vec<Value>, b: &Vec<Value>| reference_cmp(false, &a[0], &b[0]);
    got.sort_by(by_key);
    want.sort_by(by_key);
    assert_eq!(got, want, "{context}");
    for index in table.indexes() {
        let positions: Vec<(usize, bool)> = index
            .columns()
            .iter()
            .map(|name| {
                let p = COLUMNS.iter().position(|c| c.0 == name).unwrap();
                (p, COLUMNS[p].2 == Some("nocase"))
            })
            .collect();
        let mut order = read.clone();
        order.sort_by(|(ia, a), (ib, b)| {
            positions
                .iter()
                .map(|&(p, nocase)| reference_cmp(nocase, &a[p], &b[p]))
                .find(|o| o.is_ne())
                .unwrap_or(Ordering::Equal)
                .then(ia.cmp(ib))
        });
        let ids: Vec<u64> = tx
            .index_range(
                table,
                index.name(),
                std::ops::Bound::Unbounded,
                std::ops::Bound::Unbounded,
            )
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let want: Vec<u64> = order.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, want, "index {} after {context}", index.name());
    }
}

fn literal(g: &mut Gen, ty: Type, nulls: u64) -> E {
    if g.rng.one_in(nulls) {
        e(K::Lit(Value::Null))
    } else {
        e(K::Lit(g.literal(ty)))
    }
}

/// The random statements, and what each did, counted.
#[derive(Debug, Default)]
struct Seen {
    changed: [u64; 3],
    evaluation: u64,
    refused: std::collections::BTreeMap<String, u64>,
    through_an_index: u64,
    /// The model's scan fails on a `WHERE`, and the layer, through an index, wrote.
    index_ran_where_scan_fails: u64,
    /// The same, by a statement whose filter's conjuncts that cannot fail came first, with
    /// no index (`docs/sql-filter-order-plan.md`).
    ordered_ran_where_scan_fails: u64,
    /// Statements with a tail that changed rows.
    with_a_tail: u64,
    /// Statements with an assignment to several columns.
    several: u64,
}

#[test]
fn random_writes_against_a_model() {
    let (_c, _magoi, db) = setup_tables("sql_write_model");
    let mut tx = db.begin().unwrap();
    let none = Params::new();
    for text in std::iter::once(CREATE).chain(INDEXES) {
        sql::execute(&mut tx, &sql::prepare(text).unwrap(), &none).unwrap();
    }
    tx.commit().unwrap();
    let table = db.begin().unwrap().table("w").unwrap().unwrap();
    let uniques: Vec<Unique> = table
        .indexes()
        .filter(|i| i.is_unique())
        .map(|i| Unique {
            name: i.name().to_string(),
            columns: i
                .columns()
                .iter()
                .map(|name| {
                    let p = COLUMNS.iter().position(|c| c.0 == name).unwrap();
                    (p, COLUMNS[p].2 == Some("nocase"))
                })
                .collect(),
        })
        .collect();
    let indexes: Vec<Index> = table.indexes().cloned().collect();
    let mut rng = Rng::new(501);
    let mut model: Vec<Vec<Value>> = Vec::new();
    let mut seen = Seen::default();
    let mut statements = 0u64;
    let half = model::SearchHalf::start();
    let searched = VALUES_SEARCHED.get();
    for _round in 0..16 {
        let mut tx = db.begin().unwrap();
        let mut rows = model.clone();
        for _ in 0..30 {
            // Two in four of them with every list of constants searched.
            half.statement(statements / 2);
            let mut g = Gen { rng: &mut rng };
            let kind = if rows.len() < 8 { 0 } else { g.rng.below(3) };
            let (text, expected, after, index_alternative) = match kind {
                0 => {
                    // One to four rows of literals; `id` from a small range, so that a
                    // key the table holds comes up, and now and then NULL.
                    let n = 1 + g.rng.below(4);
                    let mut values: Vec<Vec<E>> = (0..n)
                        .map(|_| {
                            let mut row = vec![if g.rng.one_in(30) {
                                e(K::Lit(Value::Null))
                            } else {
                                e(K::Lit(Value::Integer(g.rng.below(60) as i64)))
                            }];
                            for (_, ty, _) in &COLUMNS[1..] {
                                row.push(literal(&mut g, *ty, 2));
                            }
                            row
                        })
                        .collect();
                    let mut text = String::from("INSERT INTO w VALUES ");
                    for (k, row) in values.iter_mut().enumerate() {
                        text.push_str(if k > 0 { ", (" } else { "(" });
                        for (j, x) in row.iter_mut().enumerate() {
                            if j > 0 {
                                text.push_str(", ");
                            }
                            write(x, &mut text);
                        }
                        text.push(')');
                    }
                    let new: Vec<Vec<Value>> = values
                        .iter()
                        .map(|row| row.iter().map(|x| model::eval(x, &[]).unwrap()).collect())
                        .collect();
                    let batch: Vec<_> = new.iter().map(|r| (None, r.clone())).collect();
                    match refusal(&uniques, &rows, &batch) {
                        Some(why) => (text, Outcome::Refused(why), None, None),
                        None => {
                            let mut after = rows.clone();
                            after.extend(new);
                            (text, Outcome::Changed(n), Some(after), None)
                        }
                    }
                }
                kind => {
                    // Most `WHERE`s are of conjuncts an index answers, as `oracle`
                    // makes them; some are any BOOLEAN; a few are left out.
                    let mut filter = match g.rng.below(6) {
                        0 => None,
                        1 => Some(g.of(Type::Boolean, 3)),
                        _ => Some(random_where(&mut g, &indexes)),
                    };
                    let mut set: Vec<(usize, E)> = Vec::new();
                    let mut text = if kind == 1 {
                        let mut columns: Vec<usize> =
                            (0..COLUMNS.len()).filter(|_| g.rng.one_in(3)).collect();
                        if columns.is_empty() {
                            columns.push(1 + g.rng.below(6) as usize);
                        }
                        let mut text = String::from("UPDATE w SET ");
                        for &c in &columns {
                            // `id` mostly shifts, so that the key's check is met.
                            let x = if c == 0 && g.rng.one_in(2) {
                                e(K::Arith(
                                    '+',
                                    Box::new(e(K::Col(0))),
                                    Box::new(e(K::Lit(Value::Integer(g.rng.below(3) as i64)))),
                                ))
                            } else if c != 0 && g.rng.one_in(3) {
                                literal(&mut g, COLUMNS[c].1, 3)
                            } else {
                                g.stored(COLUMNS[c].1, 2)
                            };
                            set.push((c, x));
                        }
                        seen.several += u64::from(write_set(&mut g, &mut set, &mut text));
                        text
                    } else {
                        String::from("DELETE FROM w")
                    };
                    if let Some(filter) = &mut filter {
                        text.push_str(" WHERE ");
                        write(filter, &mut text);
                    }
                    let tail = Tail::random(&mut g, 2);
                    if let Some(tail) = &tail {
                        tail.write(&mut text);
                    }
                    // The rows the statement takes, the model's rows being in row id
                    // order: by a scan, which fails where a `WHERE` it evaluates fails;
                    // and passing over those, as an index may.
                    let values: Vec<&Vec<Value>> = rows.iter().collect();
                    let keep = |row: &[Value]| match &filter {
                        None => Some(true),
                        // Its conjuncts in turn, as the layer tests a filter.
                        Some(f) => model::keeps(&model::filter_conjuncts(f), row).ok(),
                    };
                    let scanned = taken(&values, tail.as_ref(), keep, false);
                    let where_fails = scanned.is_none();
                    let taken_rows = taken(&values, tail.as_ref(), keep, true)
                        .expect("a WHERE passed over never fails");
                    // What the assignments give for each row taken.
                    let mut fails = false;
                    let mut kept: Vec<(usize, Vec<Value>)> = Vec::new();
                    for k in taken_rows {
                        let row = &rows[k];
                        let mut new = row.clone();
                        for (c, x) in &set {
                            match model::eval(x, row) {
                                Ok(v) => new[*c] = v,
                                Err(_) => fails = true,
                            }
                        }
                        kept.push((k, new));
                    }
                    if tail.is_some() && !where_fails && !fails && !kept.is_empty() {
                        seen.with_a_tail += 1;
                    }
                    // What writing the kept rows gives.
                    let written = || {
                        let n = kept.len() as u64;
                        if kind == 2 {
                            let mut after = rows.clone();
                            let mut gone: Vec<usize> = kept.iter().map(|(k, _)| *k).collect();
                            gone.sort_unstable();
                            for k in gone.into_iter().rev() {
                                after.remove(k);
                            }
                            return (Outcome::Changed(n), Some(after));
                        }
                        let batch: Vec<_> = kept
                            .iter()
                            .map(|(k, new)| (Some(&rows[*k]), new.clone()))
                            .collect();
                        match refusal(&uniques, &rows, &batch) {
                            Some(why) => (Outcome::Refused(why), None),
                            None => {
                                let mut after = rows.clone();
                                for (k, new) in &kept {
                                    after[*k] = new.clone();
                                }
                                (Outcome::Changed(n), Some(after))
                            }
                        }
                    };
                    if fails {
                        (text, Outcome::Evaluation, None, None)
                    } else if where_fails {
                        (text, Outcome::Evaluation, None, Some(written()))
                    } else {
                        let (outcome, after) = written();
                        (text, outcome, after, None)
                    }
                }
            };
            let prepared = sql::prepare(&text).unwrap_or_else(|err| panic!("{text}: {err}"));
            // One statement in two as written, the other in the default order.
            statements += 1;
            let choices = match statements % 2 {
                0 => written(&Choices::default()),
                _ => Choices::default(),
            };
            let plan = sql::create_plan_with(&tx, &prepared, &none, &choices)
                .unwrap_or_else(|err| panic!("{text}: {err:?}"));
            let through_an_index = format!("{plan:?}").contains("access: Index");
            seen.through_an_index += u64::from(through_an_index);
            let got = outcome_of(exec::run(&mut tx, plan), &text);
            let after = match index_alternative {
                Some((alternative, after)) if got != expected => {
                    let ordered = choices.filter_order() == FilterOrder::CannotFailFirst;
                    assert!(
                        through_an_index || ordered,
                        "{text}: {got:?}, where {expected:?}"
                    );
                    assert_eq!(got, alternative, "{text}");
                    match through_an_index {
                        true => seen.index_ran_where_scan_fails += 1,
                        false => seen.ordered_ran_where_scan_fails += 1,
                    }
                    after
                }
                _ => {
                    assert_eq!(got, expected, "{text}");
                    after
                }
            };
            match &got {
                Outcome::Changed(_) => seen.changed[kind as usize] += 1,
                Outcome::Evaluation => seen.evaluation += 1,
                Outcome::Refused(why) => *seen.refused.entry(why.clone()).or_default() += 1,
            }
            if let Some(after) = after {
                rows = after;
            }
            check(&tx, &table, &rows, &text);
        }
        tx.commit().unwrap();
        model = rows;
        let tx = db.begin().unwrap();
        check(&tx, &table, &model, "the commit");
    }
    let searched = VALUES_SEARCHED.get() - searched;
    eprintln!("write_model: {searched} values searched for in a sorted list");
    assert!(searched > 10, "searched {searched}");
    eprintln!("write_model: {seen:?}");
    assert!(seen.several > 20, "{seen:?}");
    assert!(seen.changed.iter().all(|&n| n > 15), "{seen:?}");
    assert!(
        seen.evaluation > 8
            && seen.through_an_index > 80
            && seen.index_ran_where_scan_fails > 0
            && seen.ordered_ran_where_scan_fails > 0,
        "{seen:?}"
    );
    assert!(seen.with_a_tail > 15, "{seen:?}");
    for why in [
        "NotNull id",
        "Duplicate w_pkey",
        "Duplicate w_i_key",
        "Duplicate w_n_key",
        "DuplicateRows w_pkey",
        "DuplicateRows w_i_key",
        "DuplicateRows w_n_key",
    ] {
        assert!(
            seen.refused.get(why).is_some_and(|&n| n > 0),
            "no {why}: {seen:?}"
        );
    }
}
