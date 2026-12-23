//! Shared helpers: a simulated cluster with one `named` partition, for the store, which
//! needs no type of its own (the table model's keys lie below `named`'s system keys),
//! or one `tables` partition and its handle; the tests' commit loop; the model's error
//! inside a call's; and random values of each type.

use std::io::Read;
use std::sync::Arc;

use crate::engine::{self, CommitRejection, Engine, Head, Partition, Snapshot};
use crate::model::tables::Collations;
use crate::model::tables::merge::{Paths, Tables};
use crate::model::tables::rows_keys;
use crate::model::tables::value::decode_row_id;
use crate::model::tables::worth_another_attempt;
use crate::model::tables::{self, Column, Db, Index, Tx, Type, Value};
use crate::model::{Backoff, named};
use crate::partition::Registry;
use crate::test_support::{
    Rng, SimCluster, SimConnector, client_cluster, client_cluster_with, client_partition,
    client_settings,
};

pub(super) type Sim = SimConnector;

/// The chunks of `table`'s rows in `s`, in key order: each one's fence and its bytes.
pub(super) fn chunks<S: Snapshot>(s: &S, table: u32) -> Vec<(u64, Vec<u8>)> {
    (s.keys(rows_keys(table)))
        .map(|key| {
            let mut record = s.record(key.unwrap()).unwrap();
            let mut bytes = Vec::new();
            record.read_to_end(&mut bytes).unwrap();
            (record.key().as_u128() as u64, bytes)
        })
        .collect()
}

/// The row ids of a chunk's entries, in the order stored.
pub(super) fn ids_of(chunk: &[u8]) -> Vec<u64> {
    let entries = chunk.strip_suffix(&[0xFF]).expect("an entry's end");
    (entries.split(|&b| b == 0xFF))
        .map(|entry| decode_row_id(entry).expect("a row id"))
        .collect()
}

/// Checks the chunks of `table`'s rows in `s`, whose writes cut at `max` bytes: the ids go
/// up, each above the fence before and at most its own chunk's, no chunk is empty, and none
/// with two rows is longer than `max`. Returns the ids of each chunk with its fence.
pub(super) fn check_chunks<S: Snapshot>(s: &S, table: u32, max: usize) -> Vec<(u64, Vec<u64>)> {
    let mut least = 0;
    let found: Vec<(u64, Vec<u64>)> = (chunks(s, table).into_iter())
        .map(|(fence, bytes)| {
            let ids = ids_of(&bytes);
            assert!(
                bytes.len() <= max || ids.len() == 1,
                "{} bytes",
                bytes.len()
            );
            for &id in &ids {
                assert!(least <= id && id <= fence, "{least} <= {id} <= {fence}");
                least = id.saturating_add(1);
            }
            least = fence.saturating_add(1);
            (fence, ids)
        })
        .collect();
    found
}

/// A cluster, a system on it and a `named` partition named "db". Bind all three, so
/// that they drop in reverse order.
pub(super) fn setup(name: &str) -> (SimCluster, Engine<Sim>, Partition<Sim>) {
    let c = client_cluster(name);
    let engine = c.engine(client_settings());
    let db = client_partition(&engine, "db", named::KIND);
    (c, engine, db)
}

/// A cluster, a system on it and a handle on a `tables` partition named "db", shared
/// with the SQL layer's tests.
pub(super) use crate::test_support::{reference_cmp, setup_tables};

/// The tests' commit loop on the table model: runs `f` on a new transaction and
/// commits it; a rejection worth another attempt runs `f` again on the new head after
/// the backoff's wait; a commit in doubt is resumed once, and `f` never runs again while
/// a commit's outcome is unknown. An error from `f` is returned as it is.
pub(super) fn transact<T>(
    db: &Db<Sim>,
    mut f: impl FnMut(&mut Tx<Sim>) -> Result<T, engine::Error>,
) -> Result<(T, Head), engine::Error> {
    let backoff = Backoff::default();
    let mut attempt = 0;
    loop {
        attempt += 1;
        let mut tx = db.begin()?;
        let value = f(&mut tx)?;
        let result = match tx.commit() {
            Err(engine::Error::InDoubt(pending)) => db.partition().resume(pending),
            other => other,
        };
        match result {
            Ok(head) => return Ok((value, head)),
            Err(engine::Error::Rejected { reason, .. })
                if backoff.another_after(attempt) && worth_another_attempt(&reason) =>
            {
                backoff.wait(db.partition(), attempt);
            }
            Err(err) => return Err(err),
        }
    }
}

/// The model's error inside a call's error.
pub(super) fn model_err<T: std::fmt::Debug>(result: Result<T, engine::Error>) -> tables::Error {
    match result.unwrap_err() {
        engine::Error::Model(inner) => *inner.downcast::<tables::Error>().unwrap(),
        err => panic!("not the model's error: {err:?}"),
    }
}

/// The detail of a commit's rejection, failing the test if it was not a conflict.
pub(super) fn conflict<T: std::fmt::Debug>(result: Result<T, engine::Error>) -> Vec<u8> {
    match result.unwrap_err() {
        engine::Error::Rejected {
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
pub(super) fn setup_counting(name: &str) -> (SimCluster, Engine<Sim>, Db<Sim>, Arc<Paths>) {
    let paths = Arc::new(Paths::default());
    let mut registry = Registry::new();
    crate::model::register::<named::Named>(&mut registry);
    Tables::new(Collations::new())
        .counting(paths.clone())
        .register(&mut registry);
    let c = client_cluster_with(name, |c| c.registry = registry);
    let engine = c.engine(client_settings());
    let db = Db::new(&client_partition(&engine, "db", tables::KIND)).unwrap();
    (c, engine, db, paths)
}

/// Values of `ty` that collide, tie and sit at the edges, NULL among them.
pub(super) fn pick(rng: &mut Rng, ty: Type) -> Value {
    if rng.one_in(6) {
        return Value::Null;
    }
    match ty {
        Type::Integer => Value::Integer(match rng.below(8) {
            0 => i64::MIN,
            1 => i64::MAX,
            2 => -1,
            3 => 0,
            _ => rng.below(12) as i64 - 4,
        }),
        Type::Real => Value::Real(match rng.below(8) {
            0 => f64::NAN,
            1 => -f64::NAN,
            2 => -0.0,
            3 => 0.0,
            4 => f64::NEG_INFINITY,
            5 => f64::from_bits(u64::MAX),
            _ => rng.below(6) as f64 - 2.5,
        }),
        Type::Boolean => Value::Boolean(rng.one_in(2)),
        Type::Text => {
            let words = [
                "",
                "a",
                "A",
                "ab",
                "AB",
                "aB\u{0}",
                "abcdefgh",
                "ABCDEFGHi",
                "abcdefghj",
                "U0000000001",
                "U0000000002",
                "u0000000002",
                "é",
                "É",
            ];
            if rng.one_in(10) {
                // Large: read from its record at every comparison.
                Value::text(format!("{}{}", "Q".repeat(300), rng.below(3)))
            } else {
                Value::text(words[rng.below(words.len() as u64) as usize])
            }
        }
        Type::Blob => {
            let blobs: [&[u8]; 8] = [
                b"",
                b"\0",
                b"\0\0",
                &[0xFF; 3],
                &[0xFE, 0xFF],
                b"abcdefgh",
                b"abcdefgh\0",
                b"abcdefghz",
            ];
            if rng.one_in(10) {
                Value::blob(vec![0xFF; 300 + rng.below(2) as usize])
            } else {
                Value::blob(blobs[rng.below(blobs.len() as u64) as usize])
            }
        }
    }
}

/// The columns of the model of fifteen indexes: every type, TEXT in both collations,
/// and `u` for a unique index.
pub(super) fn fifteen_columns() -> Vec<Column> {
    vec![
        Column::new("i", Type::Integer),
        Column::new("r", Type::Real),
        Column::new("b", Type::Boolean),
        Column::new("t", Type::Text),
        Column::new("n", Type::Text).collate("nocase"),
        Column::new("x", Type::Blob),
        Column::new("u", Type::Integer),
    ]
}

/// The fifteen indexes: every type with both forms of slot, an index of two columns,
/// and a unique one.
pub(super) fn fifteen_indexes() -> Vec<Index> {
    vec![
        Index::new("i", &["i"]),
        Index::new("i_np", &["i"]).without_prefix(),
        Index::new("r", &["r"]),
        Index::new("r_np", &["r"]).without_prefix(),
        Index::new("b", &["b"]),
        Index::new("b_np", &["b"]).without_prefix(),
        Index::new("t", &["t"]),
        Index::new("t_p", &["t"]).with_prefix(),
        Index::new("n", &["n"]),
        Index::new("n_p", &["n"]).with_prefix(),
        Index::new("x", &["x"]),
        Index::new("x_p", &["x"]).with_prefix(),
        Index::new("n_i", &["n", "i"]).with_prefix(),
        Index::new("i_n", &["i", "n"]),
        Index::new("u", &["u"]).unique(),
    ]
}
