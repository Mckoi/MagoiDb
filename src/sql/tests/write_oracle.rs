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
//! `sc` has no unique key, and no statement assigns `id`, so no key is refused here;
//! `write_model` has those.

use super::model::{self, COLUMNS, E, Gen, truth, write};
use super::oracle::{indexes, random_where, twins};
use super::support::{Sim, setup_tables};
use crate::model::tables::{Db, Tx, Value};
use crate::sql::exec::run_with;
use crate::sql::{self, Error, Params};
use crate::test_support::Rng;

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
    let mut tx = db.begin().unwrap();
    let prepared = sql::prepare(text).unwrap_or_else(|err| panic!("{text}: {err}"));
    let plan = sql::create_plan(&tx, &prepared, &Params::new())
        .unwrap_or_else(|err| panic!("{text}: {err:?}"));
    let indexed = format!("{plan:?}").contains("access: Index");
    let got = changed(run_with(&mut tx, plan, factor), text);
    (got, read(&tx, name), indexed)
}

/// The rows the reference gives for the statement: for each row whose `WHERE` is TRUE,
/// its new values, or none for a `DELETE`; the others as they are. `None` if a row's
/// `WHERE`, or a kept row's assignment, fails; with `skip_failing`, a row whose `WHERE`
/// fails is left as it is instead.
fn reference(
    rows: &[(u64, Vec<Value>)],
    filter: &E,
    set: Option<&[(usize, E)]>,
    skip_failing: bool,
) -> Option<(u64, Rows)> {
    let mut out = Vec::new();
    let mut n = 0;
    for (id, row) in rows {
        match model::eval(filter, row) {
            Err(_) if skip_failing => out.push((*id, row.clone())),
            Err(_) => return None,
            Ok(v) if truth(&v) != Some(true) => out.push((*id, row.clone())),
            Ok(_) => {
                n += 1;
                let Some(set) = set else { continue };
                let mut new = row.clone();
                for (c, x) in set {
                    new[*c] = model::eval(x, row).ok()?;
                }
                out.push((*id, new));
            }
        }
    }
    Some((n, out))
}

#[derive(Debug, Default)]
struct Seen {
    statements: u64,
    through_an_index: u64,
    scan_failed: u64,
    index_failed_too: u64,
    index_ran_where_scan_failed: u64,
    rows_changed: u64,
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
    for _ in 0..300 {
        let mut g = Gen { rng: &mut rng };
        let mut filter = random_where(&mut g, &indexes);
        let update = g.rng.one_in(2);
        let mut set: Vec<(usize, E)> = Vec::new();
        let mut text = if update {
            let mut columns: Vec<usize> = (1..COLUMNS.len()).filter(|_| g.rng.one_in(3)).collect();
            if columns.is_empty() {
                columns.push(1 + g.rng.below(6) as usize);
            }
            let mut text = String::from("UPDATE sc SET ");
            for (k, &c) in columns.iter().enumerate() {
                if k > 0 {
                    text.push_str(", ");
                }
                text.push_str(COLUMNS[c].0);
                text.push_str(" = ");
                let mut x = g.stored(COLUMNS[c].1, 2);
                write(&mut x, &mut text);
                set.push((c, x));
            }
            text
        } else {
            String::from("DELETE FROM sc")
        };
        text.push_str(" WHERE ");
        write(&mut filter, &mut text);
        let on_index = text.replacen(" sc", " ix", 1);
        seen.statements += 1;
        let set = update.then_some(set.as_slice());
        let (scan, scanned, _) = run_on(&db, &text, "sc", 0);
        let want = reference(&base, &filter, set, false);
        match (&scan, &want) {
            (Ok(n), Some((m, rows))) => {
                assert_eq!((n, &scanned), (m, rows), "{text}");
            }
            (Err(()), None) => assert_eq!(scanned, base, "{text}"),
            other => panic!("{text}: {other:?}"),
        }
        let alternative = reference(&base, &filter, set, true);
        for factor in [0, u64::MAX] {
            let (got, after, indexed) = run_on(&db, &on_index, "ix", factor);
            seen.through_an_index += u64::from(indexed && factor == 0);
            match (&scan, &got) {
                (Ok(n), Ok(m)) => {
                    assert_eq!((n, &after), (m, &scanned), "{on_index} with {factor}");
                    seen.rows_changed += *m;
                }
                (Ok(_), Err(())) => panic!("{on_index} with {factor}: failed where the scan ran"),
                (Err(()), Err(())) => {
                    assert_eq!(after, base, "{on_index} with {factor}");
                    seen.index_failed_too += u64::from(factor == 0);
                }
                (Err(()), Ok(m)) => {
                    assert!(indexed, "{on_index}: a scan that ran where the scan failed");
                    let Some((n, rows)) = &alternative else {
                        panic!("{on_index} with {factor}: ran where a kept row fails");
                    };
                    assert_eq!((m, &after), (n, rows), "{on_index} with {factor}");
                    seen.index_ran_where_scan_failed += u64::from(factor == 0);
                }
            }
        }
        seen.scan_failed += u64::from(scan.is_err());
    }
    eprintln!("write_oracle: {seen:?}");
    assert!(
        seen.through_an_index > 150 && seen.rows_changed > 500,
        "{seen:?}"
    );
    assert!(
        seen.scan_failed > 10 && seen.index_failed_too > 3 && seen.index_ran_where_scan_failed > 3,
        "{seen:?}"
    );
}
