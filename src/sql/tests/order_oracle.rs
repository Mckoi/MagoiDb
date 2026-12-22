//! The scan as the oracle of a tail (`docs/sql-order-limit-plan.md`, sections 13 and
//! 16, `order_oracle`): `oracle`'s twins and `model`'s rows, random `WHERE`s as
//! `oracle` makes them, random sort keys (an index's columns in order, other columns,
//! `model`'s random expressions, both directions, a written collation now and then),
//! and a random `LIMIT` and `OFFSET` two times in three.
//!
//! - **The scan gives the reference's rows**: `model`'s evaluator and a stable sort the
//!   test writes with `reference_cmp`, over the rows in row id order, then cut; or the
//!   same error, raised in the order the executor evaluates (the filter and the keys of
//!   each row in turn, then the outputs of the window's rows; with a `LIMIT` alone the
//!   filter and then the outputs of each row in turn, stopping once the window is full,
//!   `docs/sql-from-rows-plan.md`, section 2). Ties come as the stable sort leaves them.
//! - **A `LIMIT` with no sort key written**, a test of its own, statements drawn apart: the
//!   scan gives the reference's rows, or its error, exactly.
//! - **A filter's conjuncts** (`docs/sql-filter-order-plan.md`, section 9): the scan takes
//!   them in the order written, as the reference does; the indexed twin's plans in the
//!   default order, those that cannot fail first, held to the rules below, which hold that
//!   plan's section 3 too.
//! - **With `id` as the last key**, the order is total: the indexed twin gives the
//!   scan's rows, at a factor of 0, of `WALK_FACTOR` and of `u64::MAX`; where the scan
//!   fails, an error some row gives, or the rows of the reference that passes over a
//!   row whose `WHERE` fails.
//! - **Without it**, the rule for ties: the window's rows have the reference's keys
//!   place by place, a row that ties with none outside the window is among them, and
//!   each is a row the `WHERE` keeps, with its own outputs.
//! - **The proofs** (`docs/sql-proofs-plan.md`, section 19) plan both twins: a sort key on
//!   a column the `WHERE` fixes, or named again, is dropped, and the scan still gives the
//!   reference's rows in its order (counted, `keys_dropped`).
//! - **The heuristics plan's section 6** (`docs/sql-heuristics-plan.md`, section 13): every
//!   statement with keys and a window planned by cost with every section on, and run at a
//!   fixed factor, at the factor of the table's length, and at a factor of 0 with the
//!   one-row budget (`exec::order::budget`), so that every fallback it meets is read
//!   (counted, `fallbacks`, and those read, `fallbacks_read`); and the default plans at the
//!   factor of the table's length.
//! - **An index read alone under keys** (`docs/sql-new-reads-plan.md`, section 18), a test
//!   of its own: statements drawn apart that name one index's columns alone, read from the
//!   index alone and in its order where the keys allow, forced, by the rule of ties.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use super::model::{self, COLUMNS, E, Failure, Gen, K, e, key_collation, write};
use super::oracle::{indexes, random_where, twins};
use super::support::setup_tables;
use super::support::{Facts, check_known, execute_written};
use crate::model::tables::{Type, Value};
use crate::sql::exec::note::{self, Rule};
use crate::sql::exec::{self, Factor, WALK_FACTOR};
use crate::sql::plan::{Choices, Counts, InOrder, NewReads, Pick, Tuning};
use crate::sql::{self, Error, Params};
use crate::test_support::{Rng, reference_cmp};

/// A sort key: its expression, whether its TEXT is compared under `nocase`, and
/// whether it is `DESC`.
struct Key {
    x: E,
    nocase: bool,
    descending: bool,
}

/// Random keys: an index's first columns in order, one direction, one time in three;
/// else one to three of bare columns, columns with a written collation and random
/// expressions of `model`'s generator. Then `id`, if `total`.
fn random_keys(g: &mut Gen, total: bool) -> Vec<Key> {
    let mut keys = Vec::new();
    let column = |c: usize| e(K::Col(c));
    if g.rng.one_in(3) {
        let all = indexes();
        let index = &all[g.rng.below(all.len() as u64) as usize];
        let n = 1 + g.rng.below(index.columns().len() as u64) as usize;
        let descending = g.rng.one_in(2);
        for name in &index.columns()[..n] {
            let c = COLUMNS.iter().position(|col| col.0 == name).unwrap();
            keys.push((column(c), descending));
        }
    } else {
        for _ in 0..1 + g.rng.below(3) {
            let c = g.rng.below(COLUMNS.len() as u64) as usize;
            let x = match g.rng.below(6) {
                0..=2 => column(c),
                3 if COLUMNS[c].1 == Type::Text => e(K::Collate(
                    Box::new(column(c)),
                    g.pick(&["binary", "nocase"]),
                )),
                _ => {
                    let ty = g.any_type();
                    let x = g.of(ty, 2);
                    // A bare INTEGER is a position, refused: make it an expression.
                    if x.is_integer_literal() {
                        e(K::Neg(Box::new(x)))
                    } else {
                        x
                    }
                }
            };
            keys.push((x, g.rng.one_in(2)));
        }
    }
    if total {
        keys.push((column(0), g.rng.one_in(2)));
    }
    keys.into_iter()
        .map(|(x, descending)| Key {
            nocase: key_collation(&x) == "nocase",
            x,
            descending,
        })
        .collect()
}

/// Two rows' key values compared, key by key.
fn compare(keys: &[Key], a: &[Value], b: &[Value]) -> Ordering {
    for (key, (x, y)) in keys.iter().zip(a.iter().zip(b)) {
        let o = reference_cmp(key.nocase, x, y);
        let o = if key.descending { o.reverse() } else { o };
        if o.is_ne() {
            return o;
        }
    }
    Ordering::Equal
}

/// A row the reference keeps: its id, its key values and its row.
struct Kept<'a> {
    id: i64,
    keys: Vec<Value>,
    row: &'a [Value],
}

fn id_of(row: &[Value]) -> i64 {
    match row[0] {
        Value::Integer(i) => i,
        _ => unreachable!(),
    }
}

/// What the reference gives for the statement: its window of rows, each the `id` and
/// the outputs, with the key values of each, and every row kept, sorted; or the first
/// error in the executor's order. `alone` for a plan whose keys all fold to constants,
/// a `LIMIT` alone, which gives each row's outputs as it comes and stops once the window is
/// full. With `skip_failing`, a row whose `WHERE` fails is passed over.
#[allow(clippy::type_complexity)]
fn reference<'a>(
    rows: &'a [Vec<Value>],
    filter: Option<&E>,
    keys: &[Key],
    outputs: &[E],
    window: Option<(u64, u64)>,
    alone: bool,
    skip_failing: bool,
) -> Result<(Vec<Vec<Value>>, Vec<Vec<Value>>, Vec<Kept<'a>>), Failure> {
    let mut kept: Vec<Kept<'a>> = Vec::new();
    let alone = alone && window.is_some();
    if window.is_none_or(|(_, count)| count > 0) {
        for row in rows {
            if let Some((offset, count)) = window
                && alone
                && kept.len() as u64 == offset + count
            {
                break;
            }
            if let Some(filter) = filter {
                // Its conjuncts in turn, as the layer tests a filter (`model::keeps`).
                match model::keeps(&model::filter_conjuncts(filter), row) {
                    Err(_) if skip_failing => continue,
                    Err(f) => return Err(f),
                    Ok(false) => continue,
                    Ok(true) => {}
                }
            }
            let values = keys
                .iter()
                .map(|k| model::eval(&k.x, row))
                .collect::<Result<_, _>>()?;
            kept.push(Kept {
                id: id_of(row),
                keys: values,
                row,
            });
            if alone && window.is_some_and(|(offset, _)| kept.len() as u64 > offset) {
                // Its outputs come before the next row's `WHERE`.
                for o in outputs {
                    model::eval(o, row)?;
                }
            }
        }
    }
    kept.sort_by(|a, b| compare(keys, &a.keys, &b.keys));
    let (offset, count) = window.unwrap_or((0, u64::MAX));
    let (offset, count) = (offset as usize, count.min(usize::MAX as u64) as usize);
    let in_window: Vec<&Kept<'a>> = kept.iter().skip(offset).take(count).collect();
    let mut made = Vec::new();
    let mut key_values = Vec::new();
    for k in &in_window {
        let mut out = vec![Value::Integer(k.id)];
        for o in outputs {
            out.push(model::eval(o, k.row)?);
        }
        made.push(out);
        key_values.push(k.keys.clone());
    }
    Ok((made, key_values, kept))
}

/// The rows of a run, or its evaluation error.
fn result(run: Result<sql::ResultSet, Error>, text: &str) -> Result<Vec<Vec<Value>>, Failure> {
    match run {
        Ok(result) => Ok(result.rows().to_vec()),
        Err(Error::Evaluation { what, span }) => Err((what, (span.start, span.end))),
        Err(err) => panic!("{text}: {err:?}"),
    }
}

/// Every error any row can give, of its `WHERE`, its keys or its outputs.
fn every_failure(
    rows: &[Vec<Value>],
    filter: Option<&E>,
    keys: &[Key],
    outputs: &[E],
) -> BTreeSet<Failure> {
    let mut all = BTreeSet::new();
    for row in rows {
        let xs = filter
            .into_iter()
            .chain(keys.iter().map(|k| &k.x))
            .chain(outputs);
        for x in xs {
            if let Err(f) = model::eval(x, row) {
                all.insert(f);
            }
        }
    }
    all
}

#[derive(Debug, Default)]
struct Seen {
    statements: u64,
    /// Statements by cost read in an index's order where the rule sorts, and sorted where
    /// the rule reads in an index's order (`docs/sql-counts-plan.md`, section 7).
    ordered_over_sorted: u64,
    sorted_over_ordered: u64,
    total: u64,
    windows: u64,
    scan_failed: u64,
    in_index_order: BTreeMap<&'static str, u64>,
    ties_at_the_edge: u64,
    index_ran_where_scan_failed: u64,
    rows: u64,
    /// The scans whose sort keys the proofs dropped some of (`docs/sql-proofs-plan.md`,
    /// section 8).
    keys_dropped: u64,
    /// The plans by cost whose ordered read has a fallback, and the runs that read one
    /// under the one-row budget (`docs/sql-heuristics-plan.md`, section 6).
    fallbacks: u64,
    fallbacks_read: u64,
    /// Plans of `docs/sql-ordered-reads-plan.md`'s section 8, forced: an index that holds the
    /// first keys read in its order, each run sorted by the rest; and runs of them that gave
    /// rows where the scan fails.
    runs: u64,
    runs_gave_rows: u64,
}

#[test]
fn a_tail_through_an_index_gives_what_the_scan_gives() {
    let mut facts = Facts::default();
    let (_c, _magoi, db) = setup_tables("sql_order_oracle");
    let mut rng = Rng::new(811);
    let rows = model::rows(&mut rng, 60);
    let mut tx = db.begin().unwrap();
    twins(&mut tx, &rows);
    let mut seen = Seen::default();
    let indexes = indexes();
    for _ in 0..800 {
        let mut g = Gen { rng: &mut rng };
        let mut filter = (!g.rng.one_in(5)).then(|| random_where(&mut g, &indexes));
        let total = g.rng.one_in(2);
        let mut keys = random_keys(&mut g, total);
        let window = (!g.rng.one_in(3)).then(|| {
            let count = g.rng.below(9);
            let offset = if g.rng.one_in(2) { 0 } else { g.rng.below(5) };
            (offset, count)
        });
        let mut outputs: Vec<E> = (0..g.rng.below(3))
            .map(|_| {
                let ty = g.any_type();
                g.of(ty, 2)
            })
            .collect();
        let mut text = String::from("SELECT id");
        for o in &mut outputs {
            text.push_str(", ");
            write(o, &mut text);
        }
        let from = text.len();
        text.push_str(" FROM sc");
        if let Some(filter) = &mut filter {
            text.push_str(" WHERE ");
            write(filter, &mut text);
        }
        text.push_str(" ORDER BY ");
        for (i, key) in keys.iter_mut().enumerate() {
            if i > 0 {
                text.push_str(", ");
            }
            write(&mut key.x, &mut text);
            if key.descending {
                text.push_str(" DESC");
            }
        }
        if let Some((offset, count)) = window {
            text.push_str(&format!(" LIMIT {count} OFFSET {offset}"));
        }
        let on_index = format!("{} FROM ix{}", &text[..from], &text[from + 8..]);
        seen.statements += 1;
        seen.total += u64::from(total);
        seen.windows += u64::from(window.is_some());
        // The scan, against the reference.
        let prepared = sql::prepare(&text).unwrap();
        note::rules();
        let scan_plan = sql::create_plan(&tx, &prepared, &Params::new()).unwrap();
        seen.keys_dropped += u64::from(note::rules()[Rule::Keys as usize] > 0);
        super::support::check_text(&scan_plan);
        let scan_plan = format!("{scan_plan:?}");
        let alone = scan_plan.contains(", order: [], ");
        let want = reference(
            &rows,
            filter.as_ref(),
            &keys,
            &outputs,
            window,
            alone,
            false,
        );
        let scan = result(execute_written(&mut tx, &prepared, &Params::new()), &text);
        match (&scan, &want) {
            (Ok(got), Ok((made, _, _))) => assert_eq!(got, made, "{text}"),
            (Err(f), Err(g)) => assert_eq!(f, g, "{text}"),
            other => panic!("{text}: {:?}", other.0),
        }
        seen.scan_failed += u64::from(scan.is_err());
        if let Ok(rows) = &scan {
            check_known(&tx, &text, rows, true, &mut facts);
        }
        // The indexed twin, three ways.
        let prepared = sql::prepare(&on_index).unwrap();
        let plan = sql::create_plan(&tx, &prepared, &Params::new()).unwrap();
        super::support::check_text(&plan);
        let debug = format!("{plan:?}");
        for ids in ["InIndexOrder", "InReverseOrder"] {
            if debug.contains(&format!("ids: {ids}")) {
                *seen.in_index_order.entry(ids).or_default() += 1;
            }
        }
        let failures = every_failure(&rows, filter.as_ref(), &keys, &outputs);
        let alternative = reference(&rows, filter.as_ref(), &keys, &outputs, window, alone, true);
        let keyed = reference(&rows, filter.as_ref(), &keys, &[], window, alone, true);
        // Three factors; and every statement with keys and a window planned under
        // `Counts::Always` (`docs/sql-counts-plan.md`, section 12): by cost, every range
        // counted, the table given as 100,000 rows so that a read in an index's order is
        // within the budget; and as each of its first five reads, nothing counted, the
        // reads in an index's order read whole after the candidates, at two factors.
        let mut runs: Vec<(Choices, Factor, bool)> = [0, WALK_FACTOR, u64::MAX]
            .map(|f| (Choices::default(), Factor::Fixed(f), false))
            .to_vec();
        runs.push((Choices::default(), Factor::Measured, false));
        if window.is_some() && !keys.is_empty() {
            let by_cost = Choices {
                lengths: Some(vec![100_000]),
                counts: Some(Counts::Always),
                pick: Some(Pick::Chosen),
                ..Choices::default()
            };
            let chosen = format!(
                "{:?}",
                sql::create_plan_with(&tx, &prepared, &Params::new(), &by_cost).unwrap()
            );
            let ordered =
                |d: &str| d.contains("ids: InIndexOrder") || d.contains("ids: InReverseOrder");
            seen.ordered_over_sorted += u64::from(ordered(&chosen) && !ordered(&debug));
            seen.sorted_over_ordered += u64::from(!ordered(&chosen) && ordered(&debug));
            runs.push((by_cost.clone(), Factor::Fixed(WALK_FACTOR), false));
            for k in 0..5 {
                let nth = Choices {
                    counts: Some(Counts::Always),
                    pick: Some(Pick::Nth(k)),
                    ..Choices::default()
                };
                runs.push((nth.clone(), Factor::Fixed(0), false));
                runs.push((nth, Factor::Fixed(WALK_FACTOR), false));
            }
            // With every section on, given 100,000 rows: the 60 rows read give up at once at
            // the factor of the table's length, and after one row under the budget of one.
            let tuned = Choices {
                tuning: Some(Tuning::ALL),
                ..by_cost
            };
            let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &tuned).unwrap();
            seen.fallbacks += u64::from(format!("{plan:?}").contains("then: Then"));
            runs.push((tuned.clone(), Factor::Fixed(WALK_FACTOR), false));
            runs.push((tuned.clone(), Factor::Measured, false));
            // `docs/sql-ordered-reads-plan.md`'s sections 8 and 10, forced by their switch
            // (the margin off): an index that holds the first keys read in its order, each run
            // sorted, and every read in an index's order that gives up carrying on, at factors
            // 0 and `u64::MAX` and under the budget of one, by the rule of ties.
            let forced = Choices {
                in_order: Some(InOrder {
                    margin: false,
                    ..InOrder::ALL
                }),
                ..tuned.clone()
            };
            let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &forced).unwrap();
            seen.runs += u64::from(plan.to_string().contains("in order: the first"));
            runs.push((forced.clone(), Factor::Fixed(0), false));
            runs.push((forced.clone(), Factor::Fixed(u64::MAX), false));
            runs.push((forced, Factor::Fixed(0), true));
            runs.push((tuned, Factor::Fixed(0), true));
        }
        for (choices, factor, one_row) in runs {
            let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &choices).unwrap();
            super::support::check_text(&plan);
            if one_row && format!("{plan:?}").contains("then: Then") {
                seen.fallbacks_read += 1;
            }
            let was = exec::order::budget::set(one_row);
            let got = result(exec::run_with(&mut tx, plan, factor), &on_index);
            exec::order::budget::set(was);
            let factor = match factor {
                Factor::Fixed(f) => f,
                Factor::Measured => 1,
            };
            let context = format!(
                "{on_index} with {factor}, {:?} {:?} {:?} {one_row}",
                choices.pick, choices.lengths, choices.tuning
            );
            // A read forced in an index's order evaluates only the rows it reads, and one
            // that holds the first keys the rest of them only on the runs it reads: where
            // every reading fails, it may give rows (`docs/sql-ordered-reads-plan.md`,
            // section 15's third exception).
            let forced = choices.in_order.is_some();
            match (&scan, &got) {
                (Err(_), Ok(_)) if forced => seen.runs_gave_rows += 1,
                (_, Err(f)) => {
                    assert!(
                        scan.is_err() || !total,
                        "{context}: failed where the scan ran"
                    );
                    assert!(failures.contains(f), "{context}: {f:?}");
                }
                (Ok(scanned), Ok(got)) if total => assert_eq!(got, scanned, "{context}"),
                (Err(_), Ok(got)) if total => {
                    let Ok((made, _, _)) = &alternative else {
                        panic!("{context}: ran where every reading fails: {got:?}");
                    };
                    assert_eq!(got, made, "{context}");
                    seen.index_ran_where_scan_failed += u64::from(factor == 0);
                }
                (_, Ok(got)) => {
                    // Ties: by the rule, against the reference that passes over a row
                    // whose `WHERE` fails, which is the scan's where it runs. Its
                    // outputs are left out: a tied row the index keeps in place of
                    // another may give its outputs where the other fails.
                    let Ok((made, key_values, kept)) = &keyed else {
                        panic!("{context}: ran where every reading fails: {got:?}");
                    };
                    assert_eq!(got.len(), made.len(), "{context}");
                    seen.index_ran_where_scan_failed += u64::from(factor == 0 && scan.is_err());
                    let by_id: BTreeMap<i64, &Kept<'_>> = kept.iter().map(|k| (k.id, k)).collect();
                    for (place, row) in got.iter().enumerate() {
                        let k = by_id
                            .get(&id_of(row))
                            .unwrap_or_else(|| panic!("{context}: {row:?}"));
                        assert_eq!(
                            compare(&keys, &k.keys, &key_values[place]),
                            Ordering::Equal,
                            "{context}: {row:?} at {place}"
                        );
                        let outputs: Vec<Value> = outputs
                            .iter()
                            .map(|o| model::eval(o, k.row).unwrap())
                            .collect();
                        assert_eq!(row[1..], outputs, "{context}");
                    }
                    // A row of the window that ties with no row outside it is given.
                    let (offset, count) = window.unwrap_or((0, u64::MAX));
                    let outside: Vec<&Kept<'_>> = (kept.iter().enumerate())
                        .filter(|(i, _)| {
                            (*i as u64) < offset || *i as u64 >= offset.saturating_add(count)
                        })
                        .map(|(_, k)| k)
                        .collect();
                    let given: BTreeSet<i64> = got.iter().map(|r| id_of(r)).collect();
                    for (row, values) in made.iter().zip(key_values) {
                        let ties = outside
                            .iter()
                            .any(|o| compare(&keys, &o.keys, values).is_eq());
                        if ties {
                            seen.ties_at_the_edge += u64::from(factor == 0);
                        } else {
                            assert!(given.contains(&id_of(row)), "{context}: {row:?} left out");
                        }
                    }
                }
            }
            if let Ok(got) = &got {
                seen.rows += got.len() as u64;
            }
        }
    }
    eprintln!("order_oracle: {seen:?}");
    assert!(seen.total > 300 && seen.windows > 450, "{seen:?}");
    assert!(
        seen.in_index_order.values().all(|&n| n > 15) && seen.in_index_order.len() == 2,
        "{seen:?}"
    );
    assert!(
        seen.scan_failed > 30 && seen.index_ran_where_scan_failed > 3 && seen.ties_at_the_edge > 20,
        "{seen:?}"
    );
    assert!(seen.rows > 5_000 && seen.keys_dropped > 20, "{seen:?}");
    assert!(
        seen.ordered_over_sorted > 5 && seen.sorted_over_ordered > 0,
        "{seen:?}"
    );
    assert!(seen.fallbacks > 5 && seen.fallbacks_read > 5, "{seen:?}");
    assert!(seen.runs > 20, "{seen:?}");
    facts.require("order_oracle", &["not null", "one row"]);
}

/// A `LIMIT` with no sort key (`docs/sql-from-rows-plan.md`, section 2): the scan's rows, or its
/// error, are the reference's, which takes each row's `WHERE` and then its outputs. Counted: the
/// statements that fail, and those that would fail otherwise with every row's `WHERE` first.
#[test]
fn a_limit_alone_gives_the_references_rows_or_its_first_error() {
    let (_c, _magoi, db) = setup_tables("sql_order_oracle_limit");
    let mut rng = Rng::new(20_261_222);
    let rows = model::rows(&mut rng, 60);
    let mut tx = db.begin().unwrap();
    twins(&mut tx, &rows);
    let (mut ran, mut failed, mut otherwise) = (0, 0, 0);
    for _ in 0..4_000 {
        let mut g = Gen { rng: &mut rng };
        let mut filter = random_where(&mut g, &indexes());
        let mut outputs: Vec<E> = (0..1 + g.rng.below(2))
            .map(|_| {
                let ty = g.any_type();
                g.of(ty, 2)
            })
            .collect();
        let window = (g.rng.below(5), g.rng.below(30));
        let mut text = String::from("SELECT id");
        for o in &mut outputs {
            text.push_str(", ");
            write(o, &mut text);
        }
        text.push_str(" FROM sc WHERE ");
        write(&mut filter, &mut text);
        text.push_str(&format!(" LIMIT {} OFFSET {}", window.1, window.0));
        let reference = |alone| {
            let made = reference(
                &rows,
                Some(&filter),
                &[],
                &outputs,
                Some(window),
                alone,
                false,
            );
            made.map(|(made, _, _)| made)
        };
        let want = reference(true);
        let prepared = sql::prepare(&text).unwrap();
        let got = result(execute_written(&mut tx, &prepared, &Params::new()), &text);
        assert_eq!(got, want, "{text}");
        ran += usize::from(want.is_ok());
        failed += usize::from(want.is_err());
        otherwise += usize::from(reference(false) != want);
    }
    eprintln!("order_oracle, a LIMIT alone: {ran} ran, {failed} failed, {otherwise} otherwise");
    assert!(
        ran > 0 && failed > 0 && otherwise > 0,
        "{ran} {failed} {otherwise}"
    );
}

/// An index read alone under keys, forced (`docs/sql-new-reads-plan.md`, sections 14 and 18):
/// statements drawn by a generator apart, each on one index of `ix`: a `WHERE` of none to two
/// of `oracle`'s conjuncts on its columns; keys of its first columns in one direction or, one
/// time in three, one of its columns in either; outputs each key's column and, now and then,
/// another of the index's; a window two times in three. Read alone, in its index's order where
/// the keys allow (the new reads' and the ordered reads' margins off, a read of several indexes
/// and a skip off, so that the pick's index is read), at factors 0, `WALK_FACTOR` and
/// `u64::MAX` and under the one-row budget, it gives the scan's rows by the rule of ties: each
/// row's keys, read from its outputs, the reference's place by place; each row the outputs of a
/// row the `WHERE` keeps; and a row of the window that ties with no row outside it given. Where
/// the scan fails, a failure some row gives, or the rows of the reference that passes over a
/// row whose `WHERE` fails, by the same rule.
#[test]
fn an_index_read_alone_under_keys_gives_the_scans_rows() {
    let (_c, _magoi, db) = setup_tables("sql_order_oracle_alone");
    let mut rng = Rng::new(811);
    let rows = model::rows(&mut rng, 60);
    let mut tx = db.begin().unwrap();
    twins(&mut tx, &rows);
    let mut drawn = Rng::new(0x006f_7264_6572);
    let indexes = indexes();
    let forced = Choices {
        new_reads: Some(NewReads {
            margin: false,
            merged: false,
            skipped: false,
            ..NewReads::ALL
        }),
        in_order: Some(InOrder {
            margin: false,
            ..InOrder::ALL
        }),
        ..Choices::default()
    };
    let (mut statements, mut alone, mut in_order) = (0, 0, 0);
    let (mut ties, mut ran_where_failed) = (0, 0);
    for _ in 0..600 {
        let mut g = Gen { rng: &mut drawn };
        let index = &indexes[g.rng.below(indexes.len() as u64) as usize];
        let columns: Vec<usize> = (index.columns().iter())
            .map(|c| COLUMNS.iter().position(|(n, ..)| n == c).expect("a column"))
            .collect();
        let pick = |g: &mut Gen| columns[g.rng.below(columns.len() as u64) as usize];
        let mut conjuncts: Vec<E> = (0..g.rng.below(3))
            .map(|_| {
                let c = pick(&mut g);
                super::oracle::conjunct(&mut g, c)
            })
            .collect();
        let mut filter = match conjuncts.len() {
            0 => None,
            1 => conjuncts.pop(),
            _ => Some(e(K::Logic(true, conjuncts))),
        };
        let key_columns: Vec<(usize, bool)> = match g.rng.one_in(3) {
            true => vec![(pick(&mut g), g.rng.one_in(2))],
            false => {
                let n = 1 + g.rng.below(columns.len() as u64) as usize;
                let descending = g.rng.one_in(2);
                columns[..n].iter().map(|&c| (c, descending)).collect()
            }
        };
        let mut keys: Vec<Key> = (key_columns.iter())
            .map(|&(c, descending)| {
                let x = e(K::Col(c));
                Key {
                    nocase: key_collation(&x) == "nocase",
                    x,
                    descending,
                }
            })
            .collect();
        let mut outputs: Vec<E> = key_columns.iter().map(|&(c, _)| e(K::Col(c))).collect();
        if g.rng.one_in(2) {
            outputs.push(e(K::Col(pick(&mut g))));
        }
        let window = (!g.rng.one_in(3)).then(|| (g.rng.below(4), g.rng.below(9)));
        let mut text = String::from("SELECT ");
        for (i, o) in outputs.iter_mut().enumerate() {
            if i > 0 {
                text.push_str(", ");
            }
            write(o, &mut text);
        }
        let from = text.len();
        text.push_str(" FROM sc");
        if let Some(filter) = &mut filter {
            text.push_str(" WHERE ");
            write(filter, &mut text);
        }
        text.push_str(" ORDER BY ");
        for (i, key) in keys.iter_mut().enumerate() {
            if i > 0 {
                text.push_str(", ");
            }
            write(&mut key.x, &mut text);
            if key.descending {
                text.push_str(" DESC");
            }
        }
        if let Some((offset, count)) = window {
            text.push_str(&format!(" LIMIT {count} OFFSET {offset}"));
        }
        let on_index = format!("{} FROM ix{}", &text[..from], &text[from + 8..]);
        statements += 1;
        // The scan, against the reference, its rows without the `id` it begins each with.
        let prepared = sql::prepare(&text).unwrap();
        let scan_plan = sql::create_plan(&tx, &prepared, &Params::new()).unwrap();
        let folded = format!("{scan_plan:?}").contains(", order: [], ");
        let reading = |skip_failing| {
            reference(
                &rows,
                filter.as_ref(),
                &keys,
                &outputs,
                window,
                folded,
                skip_failing,
            )
        };
        let without_id = |made: &[Vec<Value>]| -> Vec<Vec<Value>> {
            made.iter().map(|r| r[1..].to_vec()).collect()
        };
        let want = reading(false);
        let scan = result(execute_written(&mut tx, &prepared, &Params::new()), &text);
        match (&scan, &want) {
            (Ok(got), Ok((made, _, _))) => assert_eq!(*got, without_id(made), "{text}"),
            (Err(f), Err(g)) => assert_eq!(f, g, "{text}"),
            other => panic!("{text}: {:?}", other.0),
        }
        let failures = every_failure(&rows, filter.as_ref(), &keys, &outputs);
        let alternative = reading(true);
        // The read alone, forced.
        let prepared = sql::prepare(&on_index).unwrap();
        let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &forced).unwrap();
        super::support::check_text(&plan);
        let read_alone = (crate::sql::explain::lines(&plan.0, false).iter())
            .any(|l| l.trim_start().starts_with("rows: "));
        let debug = format!("{:?}", plan.0);
        alone += usize::from(read_alone);
        in_order += usize::from(
            read_alone && (debug.contains("InIndexOrder") || debug.contains("InReverseOrder")),
        );
        for (factor, one_row) in [
            (0, false),
            (WALK_FACTOR, false),
            (u64::MAX, false),
            (0, true),
        ] {
            let made = sql::Plan(plan.0.clone(), crate::sql::plan::Explain::No);
            let was = exec::order::budget::set(one_row);
            let got = result(
                exec::run_with(&mut tx, made, Factor::Fixed(factor)),
                &on_index,
            );
            exec::order::budget::set(was);
            let context = format!("{on_index}, forced, at {factor}, one row {one_row}");
            let got = match (&scan, got) {
                (_, Err(f)) => {
                    assert!(scan.is_err(), "{context}: failed where the scan ran: {f:?}");
                    assert!(failures.contains(&f), "{context}: {f:?}");
                    continue;
                }
                (Ok(_), Ok(got)) => got,
                (Err(_), Ok(got)) => {
                    ran_where_failed += 1;
                    got
                }
            };
            let reference = if scan.is_ok() { &want } else { &alternative };
            let Ok((made, key_values, kept)) = reference else {
                panic!("{context}: ran where every reading fails: {got:?}");
            };
            assert_eq!(got.len(), made.len(), "{context}: {got:?}");
            // Each row's keys the reference's at its place, and its outputs a kept row's.
            let mut left: Vec<Vec<Value>> = (kept.iter())
                .map(|k| {
                    outputs
                        .iter()
                        .map(|o| model::eval(o, k.row).unwrap())
                        .collect()
                })
                .collect();
            for (place, row) in got.iter().enumerate() {
                assert_eq!(
                    compare(&keys, &row[..keys.len()], &key_values[place]),
                    Ordering::Equal,
                    "{context}: {row:?} at {place}"
                );
                let at = (left.iter().position(|r| r == row))
                    .unwrap_or_else(|| panic!("{context}: {row:?} is no row kept"));
                left.swap_remove(at);
            }
            // A row of the window that ties with no row outside it is given.
            let (offset, count) = window.unwrap_or((0, u64::MAX));
            let outside: Vec<&Kept<'_>> = (kept.iter().enumerate())
                .filter(|(i, _)| (*i as u64) < offset || *i as u64 >= offset.saturating_add(count))
                .map(|(_, k)| k)
                .collect();
            for (row, values) in made.iter().zip(key_values) {
                if outside
                    .iter()
                    .any(|o| compare(&keys, &o.keys, values).is_eq())
                {
                    ties += usize::from(factor == 0 && !one_row);
                } else {
                    assert!(
                        got.contains(&row[1..].to_vec()),
                        "{context}: {row:?} left out"
                    );
                }
            }
        }
    }
    eprintln!(
        "order_oracle alone: {statements} statements, {alone} read alone, {in_order} in order, \
         {ties} ties at the edge, {ran_where_failed} ran where the scan failed"
    );
    assert!(
        alone > 150 && in_order > 80 && ties > 100,
        "{alone} {in_order} {ties}"
    );
}
