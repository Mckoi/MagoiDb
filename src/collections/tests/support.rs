//! Shared helpers: a simulated cluster with one partition, reading a collection whole,
//! and the bound the searches' costs are checked against.

use crate::collections::Error;
use crate::engine::{Edit, Engine, Partition, Snapshot, Store};
use crate::model::named;
use crate::test_support::{
    Rng, SimCluster, SimConnector, client_cluster, client_partition, client_settings,
};

pub(super) type Sim = SimConnector;

/// A cluster, a system on it and a partition of type `kind` named "db". Bind all three,
/// so that they drop in reverse order.
pub(super) fn setup(name: &str, kind: &str) -> (SimCluster, Engine<Sim>, Partition<Sim>) {
    let c = client_cluster(name);
    let engine = c.engine(client_settings());
    let db = client_partition(&engine, "db", kind);
    (c, engine, db)
}

/// Every item of an iterator that a call returned, failing the test on any error.
pub(super) fn all<T, I: Iterator<Item = Result<T, Error>>>(iter: Result<I, Error>) -> Vec<T> {
    iter.unwrap().map(Result::unwrap).collect()
}

/// `ceil(log2(n + 1))`: the most probes a binary search of `n` elements makes.
pub(super) fn probes(n: u64) -> u64 {
    u64::from(u64::BITS - n.leading_zeros())
}

/// The error a call returned.
pub(super) fn err<T: std::fmt::Debug>(result: Result<T, Error>) -> Error {
    result.unwrap_err()
}

/// For the tests' `assert_eq!`: two errors are equal if they print the same, since
/// `Error` holds errors of the client API that are not `PartialEq`.
impl PartialEq for Error {
    fn eq(&self, other: &Self) -> bool {
        format!("{self:?}") == format!("{other:?}")
    }
}

/// A model test: random calls on collections and on standard collections beside them.
pub(super) trait Model {
    /// One random call, on the collections in `tx` and on the models. `tx` is the
    /// reference model's handle in a `named` partition, and a bare transaction in a
    /// `PLAIN` one.
    fn step(&mut self, tx: &mut impl Edit, rng: &mut Rng);

    /// Checks the collections against the models, whole.
    fn check<S: Snapshot<Store = Store<Sim>>>(&self, s: &S, rng: &mut Rng);
}

/// Runs `txs` transactions of `steps` random calls each, checking after every call, and
/// again after each commit through a view of the new head, so that most reads after
/// the first transaction start from stored leaves.
pub(super) fn run<M: Model>(
    name: &str,
    kind: &str,
    seed: u64,
    txs: usize,
    steps: usize,
    model: &mut M,
) {
    let (_c, _magoi, db) = setup(name, kind);
    let mut rng = Rng::new(seed);
    for _ in 0..txs {
        let head = if kind == named::KIND {
            let mut tx = named::begin(&db).unwrap();
            steps_on(&mut tx, model, steps, &mut rng);
            tx.commit().unwrap()
        } else {
            let mut tx = db.begin().unwrap();
            steps_on(&mut tx, model, steps, &mut rng);
            tx.commit().unwrap()
        };
        model.check(&db.view_at(head.index).unwrap(), &mut rng);
    }
}

fn steps_on<E: Edit<Store = Store<Sim>>, M: Model>(
    tx: &mut E,
    model: &mut M,
    steps: usize,
    rng: &mut Rng,
) {
    for _ in 0..steps {
        model.step(tx, rng);
        model.check(&*tx, rng);
    }
}
