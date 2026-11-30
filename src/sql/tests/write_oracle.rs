//! The scan as the oracle of a write (`docs/sql-writes-plan.md`, section 15,
//! `write_oracle`): `oracle`'s twins, `ix` with its indexes and `sc` with none, given
//! `model`'s rows and committed. The same random `UPDATE` (of columns other than `id`,
//! which the rows are compared by) or `DELETE`, with `oracle`'s random `WHERE`s, is run
//! on both from that head, the index's plan by id always and by a walk always:
//!
//! - **The scan's write is the reference's**: the rows `model`'s evaluator says, or an
//!   evaluation error where it finds one.
//! - **Where the scan's runs**, the index's changes as many rows and leaves the same
//!   rows, read back by a scan of each twin.
//! - **Where the scan's fails**, the index's fails too, and leaves its twin as it was,
//!   or writes exactly the rows whose `WHERE` is TRUE (`docs/index-picking-plan.md`,
//!   section 9).
//!
//! Half the statements have a tail (`docs/sql-order-limit-plan.md`, section 13): a
//! `LIMIT` alone, or random bare columns and then `id` as the keys, so that the order
//! is total, with a `LIMIT` and an `OFFSET`. The reference takes the rows a scan would:
//! with keys every row the `WHERE` keeps, sorted and cut; with a `LIMIT` alone the rows
//! of lowest id, the `WHERE` evaluated until the window is full. The index's plan is
//! run at a factor of `WALK_FACTOR` too, where its budget can run out.
//!
//! Half the statements, drawn by a generator of their own (`support::TUNED_SEED`), since
//! every one would make the test half again as long: the index's plan as chosen run at the
//! factor of the table's length too, and the statement planned with no section of
//! `docs/sql-heuristics-plan.md` on (`Tuning::NONE`) at the three factors (its section 13),
//! each held as the plan as chosen is.
//!
//! `sc` has no unique key, and no statement assigns `id`, so no key is refused here;
//! `write_model` has those.

use std::cmp::Ordering;

use super::model::{self, COLUMNS, E, Gen, write};
use super::oracle::{indexes, random_where, twins, with_an_equality, with_an_or};
use super::support::{ANALYSED_SEED, Sim, TUNED_SEED, setup_tables};
use crate::model::tables::{Db, Tx, Value};
use crate::sql::exec::note::{self, Rule};
use crate::sql::exec::{Factor, WALK_FACTOR, run_with};
use crate::sql::plan::{Choices, Counts, Pick, Tuning};
use crate::sql::{self, Error, Params};
use crate::test_support::{Rng, reference_cmp};

/// A twin's rows, each with its id.
type Rows = Vec<(u64, Vec<Value>)>;

/// A twin's rows by a scan, with their ids.
fn read(tx: &Tx<Sim>, name: &str) -> Rows {
    let table = tx.table(name).unwrap().unwrap();
    tx.rows(&table, 0).unwrap().map(Result::unwrap).collect()
}

/// What a run gave: the rows changed, or an evaluation error.
fn changed(result: Result<sql::ResultSet, Error>, text: &str) -> Result<u64, ()> {
    match result {
        Ok(result) => Ok(result.rows_changed()),
        Err(Error::Evaluation { .. }) => Err(()),
        Err(err) => panic!("{text}: {err:?}"),
    }
}

/// Runs `text` on a new transaction of `db`'s head with `factor`: what it gave, the
/// twin `name` after it, and whether its plan read through an index.
fn run_on(db: &Db<Sim>, text: &str, name: &str, factor: u64) -> (Result<u64, ()>, Rows, bool) {
    run_picked(db, text, name, factor.into(), None, None, false)
}

/// [`run_on`], planned under `Counts::Always` and the read picked by `pick` where it is
/// given: by cost, every range counted; a candidate named, nothing counted
/// (`docs/sql-counts-plan.md`, section 12); with the sections of
/// `docs/sql-heuristics-plan.md` `tuning` says, where it is given (its section 13). Where
/// `analysed`, every table is analysed in the transaction first
/// (`docs/sql-statistics-plan.md`, section 12).
fn run_picked(
    db: &Db<Sim>,
    text: &str,
    name: &str,
    factor: Factor,
    pick: Option<Pick>,
    tuning: Option<Tuning>,
    analysed: bool,
) -> (Result<u64, ()>, Rows, bool) {
    let mut tx = db.begin().unwrap();
    if analysed {
        let analyze = sql::prepare("ANALYZE").unwrap();
        sql::execute(&mut tx, &analyze, &Params::new()).unwrap();
    }
    let prepared = sql::prepare(text).unwrap_or_else(|err| panic!("{text}: {err}"));
    let choices = Choices {
        counts: pick.map(|_| Counts::Always),
        pick,
        tuning,
        ..Choices::default()
    };
    let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &choices)
        .unwrap_or_else(|err| panic!("{text}: {err:?}"));
    super::support::check_text(&plan);
    let indexed = format!("{plan:?}").contains("access: Index");
    let got = changed(run_with(&mut tx, plan, factor), text);
    (got, read(&tx, name), indexed)
}

/// A write's tail, which `write_model` takes too: bare columns of `COLUMNS` as its keys, `id` last, or none for a
/// `LIMIT` alone; and the window.
#[derive(Debug, Clone)]
pub(super) struct Tail {
    /// Each key's column and whether it is `DESC`.
    keys: Vec<(usize, bool)>,
    offset: u64,
    count: u64,
}

impl Tail {
    /// A random tail one time in `one_in`: a `LIMIT` alone one time in three, else `id`
    /// alone, or one or two other columns and then `id`; a count from 0 to 6 and an
    /// offset from 0 to 3.
    pub(super) fn random(g: &mut Gen, one_in: u64) -> Option<Tail> {
        if !g.rng.one_in(one_in) {
            return None;
        }
        let mut keys = Vec::new();
        if !g.rng.one_in(3) {
            // `id` alone one time in three, else other columns before it.
            let others = if g.rng.one_in(3) {
                0
            } else {
                1 + g.rng.below(2)
            };
            for _ in 0..others {
                keys.push((
                    1 + g.rng.below(COLUMNS.len() as u64 - 1) as usize,
                    g.rng.one_in(2),
                ));
            }
            keys.push((0, g.rng.one_in(2)));
        }
        let count = g.rng.below(7);
        let offset = if g.rng.one_in(2) { 0 } else { g.rng.below(4) };
        Some(Tail {
            keys,
            offset,
            count,
        })
    }

    /// The tail as SQL, after a space.
    pub(super) fn write(&self, text: &mut String) {
        if !self.keys.is_empty() {
            let keys: Vec<String> = self
                .keys
                .iter()
                .map(|&(c, desc)| format!("{}{}", COLUMNS[c].0, if desc { " DESC" } else { "" }))
                .collect();
            text.push_str(" ORDER BY ");
            text.push_str(&keys.join(", "));
        }
        text.push_str(&format!(" LIMIT {} OFFSET {}", self.count, self.offset));
    }

    fn compare(&self, a: &[Value], b: &[Value]) -> Ordering {
        for &(c, desc) in &self.keys {
            let o = reference_cmp(COLUMNS[c].2 == Some("nocase"), &a[c], &b[c]);
            let o = if desc { o.reverse() } else { o };
            if o.is_ne() {
                return o;
            }
        }
        Ordering::Equal
    }
}

/// The positions among `rows`, which are in row id order, of the rows a statement
/// with `tail` takes, `keep` saying whether a row's `WHERE` is TRUE (`None` where it
/// fails): with no tail every row it keeps; with keys every row it keeps, sorted by a
/// stable sort and cut to the window; with a `LIMIT` alone the first it keeps, the
/// `WHERE` evaluated until the window is full. `None` if a `WHERE` evaluated fails,
/// unless `skip_failing`, which passes over such a row.
pub(super) fn taken(
    rows: &[&Vec<Value>],
    tail: Option<&Tail>,
    mut keep: impl FnMut(&[Value]) -> Option<bool>,
    skip_failing: bool,
) -> Option<Vec<usize>> {
    let mut kept = Vec::new();
    if tail.is_some_and(|t| t.count == 0) {
        return Some(kept);
    }
    let alone = tail.filter(|t| t.keys.is_empty());
    for (k, row) in rows.iter().enumerate() {
        if alone.is_some_and(|t| kept.len() as u64 == t.offset + t.count) {
            break;
        }
        match keep(row) {
            None if skip_failing => {}
            None => return None,
            Some(true) => kept.push(k),
            Some(false) => {}
        }
    }
    if let Some(tail) = tail {
        kept.sort_by(|&a, &b| tail.compare(rows[a], rows[b]));
        let (offset, count) = (tail.offset as usize, tail.count as usize);
        kept = kept.into_iter().skip(offset).take(count).collect();
    }
    Some(kept)
}

/// The `Debug` form of the plan of `text` on `db`'s head.
fn plan_of(db: &Db<Sim>, text: &str) -> String {
    let tx = db.begin().unwrap();
    let prepared = sql::prepare(text).unwrap();
    let plan = sql::create_plan(&tx, &prepared, &Params::new()).unwrap();
    super::support::check_text(&plan);
    format!("{plan:?}")
}

/// The rows the reference gives for the statement: for each row it takes, its new
/// values, or none for a `DELETE`; the others as they are. `None` if a row's `WHERE`,
/// or a taken row's assignment, fails; with `skip_failing`, a row whose `WHERE` fails
/// is left as it is instead.
fn reference(
    rows: &[(u64, Vec<Value>)],
    filter: &E,
    set: Option<&[(usize, E)]>,
    tail: Option<&Tail>,
    skip_failing: bool,
) -> Option<(u64, Rows)> {
    let values: Vec<&Vec<Value>> = rows.iter().map(|(_, row)| row).collect();
    // Its conjuncts in turn, as the layer tests a filter (`model::keeps`).
    let conjuncts = model::filter_conjuncts(filter);
    let keep = |row: &[Value]| model::keeps(&conjuncts, row).ok();
    let taken = taken(&values, tail, keep, skip_failing)?;
    let n = taken.len() as u64;
    let Some(set) = set else {
        let out = (rows.iter().enumerate())
            .filter(|(k, _)| !taken.contains(k))
            .map(|(_, row)| row.clone())
            .collect();
        return Some((n, out));
    };
    let mut out = rows.to_vec();
    for &k in &taken {
        for (c, x) in set {
            out[k].1[*c] = model::eval(x, &rows[k].1).ok()?;
        }
    }
    Some((n, out))
}

#[derive(Debug, Default)]
struct Seen {
    statements: u64,
    /// Writes planned under `Counts::Always` that counted a range.
    counted: u64,
    /// Writes planned again after `ANALYZE` (`docs/sql-statistics-plan.md`, section 12),
    /// and those whose plan read a table's rows from its statistics.
    analysed_ran: u64,
    analysed_met: u64,
    /// Statements with an assignment to several columns.
    several: u64,
    through_an_index: u64,
    scan_failed: u64,
    index_failed_too: u64,
    index_ran_where_scan_failed: u64,
    rows_changed: u64,
    with_a_tail: u64,
    in_index_order: u64,
    /// The statements each rule of `docs/sql-conditions-plan.md` fired on, in the order of
    /// `exec::note::Rule`.
    fired: [u64; crate::sql::exec::note::RULES],
    /// Runs planned with no section of `docs/sql-heuristics-plan.md` on, and as chosen at
    /// the factor of the table's length (its section 13).
    untuned: u64,
    measured: u64,
}

/// Writes `set`'s assignments after `SET`: each `c = x`, or now and then two side by side
/// as one assignment to several columns, `(c1, c2) = (x1, x2)`, which is the two
/// (`docs/sql-row-values-plan.md`, section 11); each value written in its place, so that
/// its span is where it stands. Gives whether it wrote one of several columns.
pub(super) fn write_set(g: &mut Gen, set: &mut [(usize, E)], text: &mut String) -> bool {
    let mut several = false;
    let mut k = 0;
    while k < set.len() {
        if k > 0 {
            text.push_str(", ");
        }
        if k + 1 < set.len() && g.rng.one_in(3) {
            let (a, b) = set.split_at_mut(k + 1);
            let ((c1, x1), (c2, x2)) = (&mut a[k], &mut b[0]);
            text.push_str(&format!("({}, {}) = (", COLUMNS[*c1].0, COLUMNS[*c2].0));
            write(x1, text);
            text.push_str(", ");
            write(x2, text);
            text.push(')');
            several = true;
            k += 2;
        } else {
            let (c, x) = &mut set[k];
            text.push_str(COLUMNS[*c].0);
            text.push_str(" = ");
            write(x, text);
            k += 1;
        }
    }
    several
}

#[test]
fn an_index_write_does_what_the_scan_write_does() {
    let (_c, _magoi, db) = setup_tables("sql_write_oracle");
    let mut rng = Rng::new(601);
    let rows = model::rows(&mut rng, 40);
    let mut tx = db.begin().unwrap();
    twins(&mut tx, &rows);
    tx.commit().unwrap();
    let base = read(&db.begin().unwrap(), "sc");
    assert_eq!(base, read(&db.begin().unwrap(), "ix"));
    let indexes = indexes();
    let mut seen = Seen::default();
    let mut share = Rng::new(ANALYSED_SEED);
    let mut tuned_share = Rng::new(TUNED_SEED);
    for _ in 0..500 {
        let mut g = Gen { rng: &mut rng };
        let filter = random_where(&mut g, &indexes);
        let update = g.rng.one_in(2);
        let mut set: Vec<(usize, E)> = Vec::new();
        let mut text = if update {
            let mut columns: Vec<usize> = (1..COLUMNS.len()).filter(|_| g.rng.one_in(3)).collect();
            if columns.is_empty() {
                columns.push(1 + g.rng.below(6) as usize);
            }
            let mut text = String::from("UPDATE sc SET ");
            for &c in &columns {
                set.push((c, g.stored(COLUMNS[c].1, 2)));
            }
            seen.several += u64::from(write_set(&mut g, &mut set, &mut text));
            text
        } else {
            String::from("DELETE FROM sc")
        };
        text.push_str(" WHERE ");
        // An `OR` the rewrite takes, one time in four (`docs/sql-conditions-plan.md`,
        // section 5), drawn after the rest, so that the statements drawn before are as
        // they were.
        let filter = with_an_or(&mut g, filter, &indexes);
        let mut filter = with_an_equality(&mut g, filter);
        write(&mut filter, &mut text);
        let tail = Tail::random(&mut g, 2);
        if let Some(tail) = &tail {
            tail.write(&mut text);
            seen.with_a_tail += 1;
        }
        let tail = tail.as_ref();
        let on_index = text.replacen(" sc", " ix", 1);
        seen.statements += 1;
        let set = update.then_some(set.as_slice());
        note::rules();
        plan_of(&db, &on_index);
        for (seen, fired) in seen.fired.iter_mut().zip(note::rules()) {
            *seen += u64::from(fired > 0);
        }
        let (scan, scanned, _) = run_on(&db, &text, "sc", 0);
        let want = reference(&base, &filter, set, tail, false);
        match (&scan, &want) {
            (Ok(n), Some((m, rows))) => {
                assert_eq!((n, &scanned), (m, rows), "{text}");
            }
            (Err(()), None) => assert_eq!(scanned, base, "{text}"),
            other => panic!("{text}: {other:?}"),
        }
        let alternative = reference(&base, &filter, set, tail, true);
        // Three factors; for half the statements, drawn apart, as chosen at the factor of the
        // table's length, and with no section of `docs/sql-heuristics-plan.md` on at three
        // factors (its section 13); and every other statement under `Counts::Always`, its
        // read by cost (every range counted) and as each of its first four candidates
        // (nothing counted; `docs/sql-counts-plan.md`, section 12): a write's rows are chosen
        // in row id order, or by keys that end in `id`.
        let fixed = [0, WALK_FACTOR, u64::MAX].map(Factor::Fixed);
        let mut runs: Vec<(Option<Pick>, Option<Tuning>, Factor, bool)> =
            fixed.map(|f| (None, None, f, false)).to_vec();
        if tuned_share.one_in(2) {
            runs.push((None, None, Factor::Measured, false));
            runs.extend(fixed.map(|f| (None, Some(Tuning::NONE), f, false)));
        }
        if seen.statements % 2 == 0 {
            runs.extend(
                [
                    Pick::Chosen,
                    Pick::Nth(0),
                    Pick::Nth(1),
                    Pick::Nth(2),
                    Pick::Nth(3),
                ]
                .map(|p| (Some(p), None, Factor::Fixed(WALK_FACTOR), false)),
            );
        }
        // A share planned again after `ANALYZE`, as chosen.
        if share.one_in(3) {
            runs.push((None, None, Factor::Fixed(WALK_FACTOR), true));
        }
        for (pick, tuning, factor, analysed) in runs {
            note::counts();
            note::analysed_reads();
            let (got, after, indexed) =
                run_picked(&db, &on_index, "ix", factor, pick, tuning, analysed);
            seen.counted += u64::from(pick.is_some() && note::counts() > 0);
            if analysed {
                seen.analysed_ran += 1;
                seen.analysed_met += u64::from(note::analysed_reads() > 0);
            }
            seen.untuned += u64::from(tuning.is_some());
            seen.measured += u64::from(factor == Factor::Measured);
            // The runs as they were before section 13's, which the counts below are of, and of
            // those the plan as chosen at a factor of 0.
            let before = tuning.is_none() && factor != Factor::Measured;
            let zero = before && pick.is_none() && factor == Factor::Fixed(0);
            let factor = format!(
                "{factor:?} {pick:?} {tuning:?}{}",
                if analysed { " analysed" } else { "" }
            );
            let factor = factor.as_str();
            if zero && plan_of(&db, &on_index).contains("Order }") {
                seen.in_index_order += 1;
            }
            seen.through_an_index += u64::from(indexed && zero);
            match (&scan, &got) {
                (Ok(n), Ok(m)) => {
                    assert_eq!((n, &after), (m, &scanned), "{on_index} with {factor}");
                    if before {
                        seen.rows_changed += *m;
                    }
                }
                (Ok(_), Err(())) => panic!("{on_index} with {factor}: failed where the scan ran"),
                (Err(()), Err(())) => {
                    assert_eq!(after, base, "{on_index} with {factor}");
                    seen.index_failed_too += u64::from(zero);
                }
                (Err(()), Ok(m)) => {
                    assert!(indexed, "{on_index}: a scan that ran where the scan failed");
                    let Some((n, rows)) = &alternative else {
                        panic!("{on_index} with {factor}: ran where a kept row fails");
                    };
                    assert_eq!((m, &after), (n, rows), "{on_index} with {factor}");
                    seen.index_ran_where_scan_failed += u64::from(zero);
                }
            }
        }
        seen.scan_failed += u64::from(scan.is_err());
    }
    eprintln!("write_oracle: {seen:?}");
    assert!(seen.several > 20, "{seen:?}");
    assert!(
        seen.through_an_index > 150 && seen.rows_changed > 500,
        "{seen:?}"
    );
    assert!(
        seen.scan_failed > 10 && seen.index_failed_too > 3 && seen.index_ran_where_scan_failed > 3,
        "{seen:?}"
    );
    assert!(
        seen.with_a_tail > 100 && seen.in_index_order > 8,
        "{seen:?}"
    );
    assert!(
        seen.fired[Rule::Factor as usize] > 20 && seen.fired[Rule::In as usize] > 20,
        "{seen:?}"
    );
    assert!(seen.fired[Rule::Inferred as usize] > 20, "{seen:?}");
    assert!(seen.counted > 100, "{seen:?}");
    assert!(
        seen.analysed_ran > 100 && seen.analysed_met > 20,
        "{seen:?}"
    );
    assert!(seen.untuned > 0 && seen.measured > 0, "{seen:?}");
}

/// An `INSERT` from a compound of two of `oracle`'s random `WHERE`s on the indexed twin,
/// into the twin with none (`docs/sql-union-plan.md`, sections 3 and 10): the rows the
/// reference gives, the first `WHERE`'s in id order and then the second's, a plain
/// `UNION`'s each once, by each plan at the factors 0, `WALK_FACTOR` and `u64::MAX`, and for
/// a third of the statements, drawn by a generator of their own (`support::TUNED_SEED`),
/// since every one would make the test twice as long, as chosen at the factor of the
/// table's length and with no section of `docs/sql-heuristics-plan.md` on (`Tuning::NONE`)
/// at the three factors (its section 13); where the reference finds an evaluation error
/// the statement is passed over.
#[test]
fn an_insert_from_a_compound_of_random_wheres() {
    let (_c, _magoi, db) = setup_tables("sql_write_oracle_union");
    let mut rng = Rng::new(1126);
    let rows = model::rows(&mut rng, 30);
    let mut tx = db.begin().unwrap();
    twins(&mut tx, &rows);
    tx.commit().unwrap();
    let indexes = indexes();
    let as_chosen = Choices::default();
    let untuned = Choices {
        tuning: Some(Tuning::NONE),
        ..Choices::default()
    };
    let mut tuned_share = Rng::new(TUNED_SEED);
    // The statements of that share.
    let (mut ran, mut plain, mut tuned) = (0, 0, 0);
    for _ in 0..200 {
        let mut g = Gen { rng: &mut rng };
        let mut wheres = [
            random_where(&mut g, &indexes),
            random_where(&mut g, &indexes),
        ];
        let all = g.rng.one_in(2);
        let mut kept: Vec<Vec<bool>> = Vec::new();
        let mut fails = false;
        for w in &wheres {
            let mut of = Vec::new();
            let conjuncts = model::filter_conjuncts(w);
            for row in &rows {
                match model::keeps(&conjuncts, row) {
                    Ok(kept) => of.push(kept),
                    Err(_) => fails = true,
                }
            }
            kept.push(of);
        }
        let mut text = String::from("INSERT INTO sc SELECT * FROM ix WHERE ");
        write(&mut wheres[0], &mut text);
        text.push_str(if all { " UNION ALL " } else { " UNION " });
        text.push_str("SELECT * FROM ix WHERE ");
        write(&mut wheres[1], &mut text);
        if fails {
            continue;
        }
        let mut want: Vec<Vec<Value>> = Vec::new();
        for (arm, of) in kept.iter().enumerate() {
            for (row, &k) in rows.iter().zip(of) {
                if k && (all || arm == 0 || !kept[0][rows.iter().position(|r| r == row).unwrap()]) {
                    want.push(row.clone());
                }
            }
        }
        if !all {
            plain += 1;
        }
        let mut runs = vec![
            (&as_chosen, Factor::Fixed(0)),
            (&as_chosen, Factor::Fixed(WALK_FACTOR)),
            (&as_chosen, Factor::Fixed(u64::MAX)),
        ];
        if tuned_share.one_in(3) {
            runs.extend([
                (&as_chosen, Factor::Measured),
                (&untuned, Factor::Fixed(0)),
                (&untuned, Factor::Fixed(WALK_FACTOR)),
                (&untuned, Factor::Fixed(u64::MAX)),
            ]);
            tuned += 1;
        }
        for (choices, factor) in runs {
            let mut tx = db.begin().unwrap();
            let prepared = sql::prepare(&text).unwrap();
            let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), choices).unwrap();
            super::support::check_text(&plan);
            let changed = run_with(&mut tx, plan, factor)
                .unwrap_or_else(|err| panic!("{text}: {err:?}"))
                .rows_changed();
            let after: Vec<Vec<Value>> = read(&tx, "sc").into_iter().map(|(_, r)| r).collect();
            let what = format!("{text} at {factor:?}, {:?}", choices.tuning);
            assert_eq!(changed, want.len() as u64, "{what}");
            assert_eq!(&after[rows.len()..], want.as_slice(), "{what}");
        }
        ran += 1;
    }
    eprintln!("write_oracle union: {ran} ran, {plain} plain");
    eprintln!("write_oracle union: {tuned} at the table's length and with no section on");
    assert!(ran > 100 && plain > 40, "{ran} ran, {plain} plain");
    assert!(
        tuned > 0,
        "{tuned} at the table's length and with no section on"
    );
}
