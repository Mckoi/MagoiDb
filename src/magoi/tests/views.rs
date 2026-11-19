//! Views and the key iterator.

use std::io::{BufRead, BufReader};
use std::ops::{Bound, RangeBounds};

use super::support::{PLAIN, cluster, partition, put_all, rk, settings};
use crate::magoi::*;
use crate::test_support::{Rng, SimConnector};

#[test]
fn a_view_never_changes() {
    let c = cluster("magoi_view");
    let magoi = c.magoi(settings());
    let db = partition(&magoi, "db", RECORDS);
    put_all(&db, &[(1, b"one")]);
    let view = db.view().unwrap();
    let head = view.head();
    assert_eq!(head, db.head().unwrap());
    put_all(&db, &[(1, b"two"), (2, b"new")]);
    assert_eq!(view.get(rk(1)).unwrap(), b"one");
    assert_eq!(view.len(rk(2)).unwrap(), 0);
    assert_eq!(view.head(), head);
    let now = db.view().unwrap();
    assert_eq!(now.get(rk(1)).unwrap(), b"two");
    assert_eq!(now.get(rk(2)).unwrap(), b"new");
}

#[test]
fn view_at_opens_each_older_version() {
    let c = cluster("magoi_view_at");
    let magoi = c.magoi(settings());
    let db = partition(&magoi, "db", RECORDS);
    let mut versions = Vec::new();
    for i in 0..5u8 {
        let line = format!("version {i}\nmore\n");
        let head = put_all(&db, &[(1, line.as_bytes()), (u128::from(i) + 10, &[i])]);
        versions.push((head, line));
    }
    for (i, (head, line)) in versions.iter().enumerate() {
        let view = db.view_at(head.index).unwrap();
        assert_eq!(view.head(), *head);
        let mut first = String::new();
        BufReader::new(view.record(rk(1)).unwrap())
            .read_line(&mut first)
            .unwrap();
        assert_eq!(first, line.lines().next().unwrap().to_string() + "\n");
        let keys: Vec<RecordKey> = view.keys(..).map(Result::unwrap).collect();
        let want: Vec<RecordKey> = [1].into_iter().chain(10..=10 + i as u128).map(rk).collect();
        assert_eq!(keys, want, "version {i}");
    }
    let last = versions.last().unwrap().0;
    assert!(matches!(
        db.view_at(last.index + 5),
        Err(Error::Partition(PartitionError::NotFound))
    ));
}

#[test]
fn keys_in_ranges_without_system_keys() {
    let c = cluster("magoi_keys");
    let magoi = c.magoi(settings());
    let below_system = *SYSTEM_KEYS.start() - 1;
    let present = [0, 1, 5, 9, 100, below_system];
    for kind in [RECORDS, PLAIN] {
        let db = partition(&magoi, kind, kind);
        let records: Vec<(u128, &[u8])> = present.iter().map(|&k| (k, &b"x"[..])).collect();
        put_all(&db, &records);
        let view = db.view().unwrap();
        if kind == RECORDS {
            // The write set is there, and is not yielded.
            assert!(view.len(WRITE_SET).unwrap() > 0);
        }
        let keys = |range: (Bound<u128>, Bound<u128>)| -> Vec<u128> {
            let range = (range.0.map(rk), range.1.map(rk));
            view.keys(range).map(|k| k.unwrap().as_u128()).collect()
        };
        use Bound::{Excluded, Included, Unbounded};
        let mut rng = Rng::new(5);
        let mut edges = vec![
            0,
            1,
            4,
            5,
            6,
            100,
            below_system,
            below_system + 1,
            u128::MAX,
        ];
        edges.extend((0..10).map(|_| u128::from(rng.below(120))));
        for &a in &edges {
            for &b in &edges {
                for range in [
                    (Included(a), Included(b)),
                    (Included(a), Excluded(b)),
                    (Excluded(a), Included(b)),
                    (Excluded(a), Excluded(b)),
                    (Included(a), Unbounded),
                    (Excluded(a), Unbounded),
                    (Unbounded, Included(b)),
                    (Unbounded, Excluded(b)),
                ] {
                    let want: Vec<u128> = present
                        .iter()
                        .copied()
                        .filter(|k| range.contains(k))
                        .collect();
                    assert_eq!(keys(range), want, "{kind} {range:?}");
                }
            }
        }
        assert_eq!(keys((Unbounded, Unbounded)), present);

        // A transaction's keys include its changes.
        let mut tx = db.begin().unwrap();
        tx.put(rk(7), b"seven").unwrap();
        tx.remove(rk(5)).unwrap();
        let keys: Vec<u128> = tx.keys(..rk(50)).map(|k| k.unwrap().as_u128()).collect();
        assert_eq!(keys, [0, 1, 7, 9], "{kind}");
    }
}

#[test]
fn keys_end_after_an_error() {
    let c = cluster("magoi_keys_error");
    let magoi = c.magoi(settings());
    let db = partition(&magoi, "db", RECORDS);
    put_all(&db, &[(1, b"one")]);
    // Holds the set that wrote, so the view gets a set that has read nothing.
    let holder = db.begin().unwrap();
    let view = db.view().unwrap();
    for i in 0..3 {
        c.stop_server(i);
    }
    let mut keys = view.keys(..);
    assert!(matches!(keys.next(), Some(Err(Error::Tree(_)))));
    assert!(keys.next().is_none());
    drop(holder);
}

#[test]
fn views_take_and_give_back_a_set() {
    let c = cluster("magoi_view_sets");
    let magoi = c.magoi(settings());
    let db = partition(&magoi, "db", RECORDS);
    let views: Vec<View<SimConnector>> = (0..3).map(|_| db.view().unwrap()).collect();
    assert!(magoi.idle_addresses().is_empty());
    drop(views);
    assert_eq!(magoi.idle_addresses().len(), 3);
}
