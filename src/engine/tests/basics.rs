//! Handles and errors across threads, partitions created and found, and the pool of
//! client sets.

use std::io;

use super::support::{PLAIN, caps, cluster, get, partition, put_all, settings};
use crate::engine::*;
use crate::test_support::SimConnector;

#[test]
fn handles_and_errors_cross_threads() {
    fn shared<T: Clone + Send + Sync>() {}
    fn sent<T: Send>() {}
    fn error<T: std::error::Error + Send + Sync + 'static>() {}
    shared::<Engine>();
    shared::<Partition>();
    shared::<Engine<SimConnector>>();
    sent::<Tx>();
    sent::<Tx<SimConnector>>();
    sent::<View>();
    sent::<View<SimConnector>>();
    error::<Error>();
}

#[test]
fn an_io_error_gives_back_the_error_it_wraps() {
    let wrapped = io::Error::from(Error::Model(Box::new(io::Error::other("a model's"))));
    let back = Error::from(wrapped);
    assert!(matches!(back, Error::Model(_)));
    assert_eq!(back.to_string(), "a model's");
    let plain = io::Error::new(io::ErrorKind::UnexpectedEof, "short");
    let Error::Io(back) = Error::from(plain) else {
        panic!("an io::Error that wraps nothing stays one");
    };
    assert_eq!(back.kind(), io::ErrorKind::UnexpectedEof);
    // An Error::Io is not wrapped twice.
    let twice = io::Error::from(Error::Io(io::Error::other("disk")));
    assert!(twice.get_ref().is_some_and(|e| !e.is::<Error>()));
}

#[test]
fn partitions_are_created_and_found() {
    let c = cluster("magoi_partitions");
    let engine = c.engine(settings());
    let db = partition(&engine, "db", PLAIN);
    assert_eq!(db.name(), "db");
    assert_eq!(db.kind(), PLAIN);
    assert_eq!(db.caps(), caps());
    // The first epoch's no-op entry, on the empty tree.
    assert_eq!(
        db.head().unwrap(),
        Head {
            index: 1,
            root: None
        }
    );
    // Creating it again with the same type and caps succeeds; with others it fails.
    engine.create_partition("db", PLAIN, caps()).unwrap();
    assert!(matches!(
        engine.create_partition("db", "other", caps()),
        Err(Error::Partition(PartitionError::Exists))
    ));
    assert!(matches!(
        engine.partition("missing"),
        Err(Error::Partition(PartitionError::NotFound))
    ));
    // Every call gave its set back: one set served them all.
    assert_eq!(engine.idle_addresses().len(), 1);
}

#[test]
fn the_pool_keeps_at_most_max_idle_sets_and_releases_the_rest() {
    let c = cluster("magoi_pool");
    let engine = c.engine(Settings {
        max_idle_sets: 2,
        ..settings()
    });
    let db = partition(&engine, "db", PLAIN);
    let txs: Vec<Tx<SimConnector>> = (0..4).map(|_| db.begin().unwrap()).collect();
    assert!(engine.idle_addresses().is_empty());
    assert!(c.released().is_empty());
    drop(txs);
    // Two sets are kept, and the other two release both their addresses.
    let idle = engine.idle_addresses();
    assert_eq!(idle.len(), 2);
    let released = c.released();
    assert_eq!(released.len(), 4);
    assert!(
        idle.iter()
            .all(|&(p, s)| !released.contains(&p) && !released.contains(&s))
    );
    put_all(&db, &[(1, b"x")]);
    assert_eq!(get(&db, 1), b"x");
    assert_eq!(engine.idle_addresses().len(), 2);
}
