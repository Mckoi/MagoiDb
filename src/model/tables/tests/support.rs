//! Shared helpers: a simulated cluster with one `named` partition, for the store, which
//! needs no type of its own (the table model's keys lie below `named`'s system keys),
//! or one `tables` partition and its handle; the tests' commit loop; the model's error
//! inside a call's; and random values of each type.

use std::cmp::Ordering;
use std::sync::Arc;

use crate::magoi::{self, CommitRejection, Head, Magoi, Partition};
use crate::model::tables::Collations;
use crate::model::tables::merge::{Paths, Tables};
use crate::model::tables::worth_another_attempt;
use crate::model::tables::{self, Db, Tx, Type, Value};
use crate::model::{Backoff, named};
use crate::partition::Registry;
use crate::test_support::{
    Rng, SimCluster, SimConnector, client_cluster, client_cluster_with, client_partition,
    client_settings,
};

pub(super) type Sim = SimConnector;

/// A cluster, a system on it and a `named` partition named "db". Bind all three, so
/// that they drop in reverse order.
pub(super) fn setup(name: &str) -> (SimCluster, Magoi<Sim>, Partition<Sim>) {
    let c = client_cluster(name);
    let magoi = c.magoi(client_settings());
    let db = client_partition(&magoi, "db", named::KIND);
    (c, magoi, db)
}

/// A cluster, a system on it and a handle on a `tables` partition named "db". Bind all
/// three, so that they drop in reverse order.
pub(super) fn setup_tables(name: &str) -> (SimCluster, Magoi<Sim>, Db<Sim>) {
    let c = client_cluster(name);
    let magoi = c.magoi(client_settings());
    let db = Db::new(&client_partition(&magoi, "db", tables::KIND)).unwrap();
    (c, magoi, db)
}

/// The tests' commit loop on the table model: runs `f` on a new transaction and
/// commits it; a rejection worth another attempt runs `f` again on the new head after
/// the backoff's wait; a commit in doubt is resumed once, and `f` never runs again while
/// a commit's outcome is unknown. An error from `f` is returned as it is.
pub(super) fn transact<T>(
    db: &Db<Sim>,
    mut f: impl FnMut(&mut Tx<Sim>) -> Result<T, magoi::Error>,
) -> Result<(T, Head), magoi::Error> {
    let backoff = Backoff::default();
    let mut attempt = 0;
    loop {
        attempt += 1;
        let mut tx = db.begin()?;
        let value = f(&mut tx)?;
        let result = match tx.commit() {
            Err(magoi::Error::InDoubt(pending)) => db.partition().resume(pending),
            other => other,
        };
        match result {
            Ok(head) => return Ok((value, head)),
            Err(magoi::Error::Rejected { reason, .. })
                if backoff.another_after(attempt) && worth_another_attempt(&reason) =>
            {
                backoff.wait(db.partition(), attempt);
            }
            Err(err) => return Err(err),
        }
    }
}

/// The model's error inside a call's error.
pub(super) fn model_err<T: std::fmt::Debug>(result: Result<T, magoi::Error>) -> tables::Error {
    match result.unwrap_err() {
        magoi::Error::Model(inner) => *inner.downcast::<tables::Error>().unwrap(),
        err => panic!("not the model's error: {err:?}"),
    }
}

/// The detail of a commit's rejection, failing the test if it was not a conflict.
pub(super) fn conflict<T: std::fmt::Debug>(result: Result<T, magoi::Error>) -> Vec<u8> {
    match result.unwrap_err() {
        magoi::Error::Rejected {
            reason: CommitRejection::Conflict(detail),
            ..
        } => detail,
        err => panic!("not a conflict: {err:?}"),
    }
}

/// A serialization failure's detail: `[1][table u32][row u64]`, big-endian.
pub(super) fn serialization(table: u32, row: u64) -> Vec<u8> {
    let mut detail = vec![1];
    detail.extend_from_slice(&table.to_be_bytes());
    detail.extend_from_slice(&row.to_be_bytes());
    detail
}

/// Bytes, most of them `0xFE` and `0xFF`, so that the escape is exercised.
pub(super) fn escapy_bytes(rng: &mut Rng, n: usize) -> Vec<u8> {
    (0..n)
        .map(|_| match rng.below(4) {
            0 => 0xFE,
            1 => 0xFF,
            _ => rng.next() as u8,
        })
        .collect()
}

/// A random string of `n` characters, some of them more than one byte long.
pub(super) fn text(rng: &mut Rng, n: usize) -> String {
    (0..n)
        .map(|_| match rng.below(8) {
            0 => 'é',
            1 => '€',
            2 => '𝄞',
            _ => char::from(b'a' + rng.below(26) as u8),
        })
        .collect()
}

/// A random length: mostly short, sometimes around the inline limit, sometimes well
/// over it.
pub(super) fn length(rng: &mut Rng) -> usize {
    match rng.below(8) {
        0 => 0,
        1 => 250 + rng.below(12) as usize,
        2 => 256 + rng.below(600) as usize,
        _ => rng.below(40) as usize,
    }
}

/// A random value of type `ty`, NULL one time in five if `nullable`.
pub(super) fn value(rng: &mut Rng, ty: Type, nullable: bool) -> Value {
    if nullable && rng.one_in(5) {
        return Value::Null;
    }
    match ty {
        Type::Integer => Value::Integer(match rng.below(5) {
            0 => i64::MIN,
            1 => i64::MAX,
            2 => rng.below(3) as i64 - 1,
            _ => rng.next() as i64 >> rng.below(64),
        }),
        Type::Real => Value::Real(match rng.below(6) {
            0 => f64::NAN,
            1 => -0.0,
            2 => f64::NEG_INFINITY,
            _ => f64::from_bits(rng.next()),
        }),
        Type::Boolean => Value::Boolean(rng.one_in(2)),
        Type::Text => {
            let n = length(rng);
            Value::Text(text(rng, n))
        }
        Type::Blob => {
            let n = length(rng);
            Value::Blob(escapy_bytes(rng, n))
        }
    }
}

/// A cluster like [`setup_tables`]'s, whose merge function counts in the `Paths` it
/// returns how many tables it took whole and how many by the four passes.
pub(super) fn setup_counting(name: &str) -> (SimCluster, Magoi<Sim>, Db<Sim>, Arc<Paths>) {
    let paths = Arc::new(Paths::default());
    let mut registry = Registry::new();
    crate::model::register::<named::Named>(&mut registry);
    Tables::new(Collations::new())
        .counting(paths.clone())
        .register(&mut registry);
    let c = client_cluster_with(name, |c| c.registry = registry);
    let magoi = c.magoi(client_settings());
    let db = Db::new(&client_partition(&magoi, "db", tables::KIND)).unwrap();
    (c, magoi, db, paths)
}

/// How two values of one column are ordered in an index, written apart from the code
/// under test: NULL first; INTEGER and REAL as numbers (REAL by `total_cmp`); false
/// before true; TEXT as bytes, or for `nocase` as bytes with ASCII letters in lower case;
/// BLOB as bytes.
pub(super) fn reference_cmp(nocase: bool, a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Less,
        (_, Value::Null) => Ordering::Greater,
        (Value::Integer(x), Value::Integer(y)) => x.cmp(y),
        (Value::Real(x), Value::Real(y)) => x.total_cmp(y),
        (Value::Boolean(x), Value::Boolean(y)) => x.cmp(y),
        (Value::Text(x), Value::Text(y)) if nocase => x
            .to_ascii_lowercase()
            .as_bytes()
            .cmp(y.to_ascii_lowercase().as_bytes()),
        (Value::Text(x), Value::Text(y)) => x.as_bytes().cmp(y.as_bytes()),
        (Value::Blob(x), Value::Blob(y)) => x.cmp(y),
        (a, b) => panic!("values of two types: {a:?} {b:?}"),
    }
}
