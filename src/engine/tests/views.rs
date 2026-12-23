//! Views and the key iterator.

use std::io::{BufRead, BufReader, Read, Seek};
use std::ops::{Bound, RangeBounds};
use std::time::{Duration, UNIX_EPOCH};

use super::support::{PLAIN, cluster, partition, put_all, rk, settings};
use crate::engine::*;
use crate::test_support::{Rng, SimConnector};
use crate::wire::Time;

#[test]
fn a_view_never_changes() {
    let c = cluster("magoi_view");
    let engine = c.engine(settings());
    let db = partition(&engine, "db", PLAIN);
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
    let engine = c.engine(settings());
    let db = partition(&engine, "db", PLAIN);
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

/// `version_at` finds the version that was the newest at each moment, from before the
/// partition was made to after its last commit. Some of the entries have moved out of
/// memory to the old file.
#[test]
fn version_at_finds_the_version_that_was_the_newest() {
    let c = cluster("magoi_version_at");
    let engine = c.engine(settings());
    let time = |now: Time| UNIX_EPOCH + Duration::from_millis(now.0);
    let before = c.network.now();
    c.network.run_for(Duration::from_millis(50));
    let db = partition(&engine, "db", PLAIN);
    let first = db.head().unwrap();
    let mut known = vec![(c.network.now(), first)];
    for i in 0..12u8 {
        c.network.run_for(Duration::from_millis(u64::from(i) * 7));
        let head = put_all(&db, &[(1, &[i + 1])]);
        known.push((c.network.now(), head));
    }
    assert!(matches!(
        db.version_at(time(before)),
        Err(Error::Partition(PartitionError::NotFound))
    ));
    assert!(matches!(
        db.version_at(UNIX_EPOCH - Duration::from_secs(1)),
        Err(Error::Partition(PartitionError::NotFound))
    ));
    for (at, head) in &known {
        assert_eq!(db.version_at(time(*at)).unwrap(), *head);
    }
    let last = known.last().unwrap();
    assert_eq!(
        db.version_at(time(Time(last.0.0 + 86_400_000))).unwrap(),
        last.1
    );
    assert_eq!(
        db.view_at(known[3].1.index).unwrap().get(rk(1)).unwrap(),
        [3]
    );
}

#[test]
fn keys_in_ranges_the_top_keys_included() {
    let c = cluster("magoi_keys");
    let engine = c.engine(settings());
    let below_system = u128::MAX - 0x10000;
    let present = [0, 1, 5, 9, 100, below_system, below_system + 1, u128::MAX];
    {
        let kind = PLAIN;
        let db = partition(&engine, kind, kind);
        let records: Vec<(u128, &[u8])> = present.iter().map(|&k| (k, &b"x"[..])).collect();
        put_all(&db, &records);
        let view = db.view().unwrap();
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
    let engine = c.engine(settings());
    let db = partition(&engine, "db", PLAIN);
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
    let engine = c.engine(settings());
    let db = partition(&engine, "db", PLAIN);
    let views: Vec<View<SimConnector>> = (0..3).map(|_| db.view().unwrap()).collect();
    assert!(engine.idle_addresses().is_empty());
    drop(views);
    assert_eq!(engine.idle_addresses().len(), 3);
}

/// A snapshot with only what the trait asks for, so that `record_from` is the default's.
struct Plain<'a>(&'a View<SimConnector>);

impl Snapshot for Plain<'_> {
    type Store = Store<SimConnector>;

    fn record(&self, key: RecordKey) -> Result<Record<'_, Self::Store>, Error> {
        self.0.record(key)
    }

    fn keys(&self, range: impl RangeBounds<RecordKey>) -> Keys<'_, Self::Store> {
        self.0.keys(range)
    }
}

/// Every record from `from` on, through one handle.
fn walk(snapshot: &impl Snapshot, from: u128) -> Vec<(u128, Vec<u8>)> {
    let mut out = Vec::new();
    let Some(mut record) = snapshot.record_from(rk(from)).unwrap() else {
        return out;
    };
    loop {
        let mut bytes = Vec::new();
        record.read_to_end(&mut bytes).unwrap();
        assert_eq!(record.len(), bytes.len() as u64);
        out.push((record.key().as_u128(), bytes));
        if !record.next_record().unwrap() {
            // The handle stays on the last record, at the position it was at.
            assert_eq!(record.key().as_u128(), out.last().unwrap().0);
            assert_eq!(record.stream_position().unwrap(), record.len());
            return out;
        }
        assert_eq!(record.stream_position().unwrap(), 0);
    }
}

#[test]
fn a_handle_goes_on_from_the_first_record_at_a_key() {
    let c = cluster("magoi_record_from");
    let engine = c.engine(settings());
    let db = partition(&engine, "db", PLAIN);
    assert_eq!(walk(&db.view().unwrap(), 0), []);
    let long = [7; 90];
    let held: [(u128, &[u8]); 5] = [
        (1, b"one"),
        (4, &long),
        (5, b"5"),
        (90, b"ninety"),
        (u128::MAX, b"last"),
    ];
    let old = db.head().unwrap();
    put_all(&db, &held);
    let want = |from: u128| -> Vec<(u128, Vec<u8>)> {
        let from = held.iter().filter(|(k, _)| *k >= from);
        from.map(|(k, bytes)| (*k, bytes.to_vec())).collect()
    };
    let view = db.view().unwrap();
    let mut tx = db.begin().unwrap();
    for from in [0, 1, 2, 4, 5, 6, 90, 91, u128::MAX] {
        assert_eq!(walk(&view, from), want(from), "from {from}");
        assert_eq!(walk(&Plain(&view), from), want(from), "from {from}");
        assert_eq!(walk(&tx, from), want(from), "from {from}");
    }
    assert_eq!(walk(&db.view_at(old.index).unwrap(), 0), []);
    // A transaction's own changes are there, and a view does not see them.
    tx.remove(rk(4)).unwrap();
    tx.put(rk(3), b"three").unwrap();
    let mut mine = want(0);
    mine[1] = (3, b"three".to_vec());
    assert_eq!(walk(&tx, 0), mine);
    assert_eq!(walk(&view, 0), want(0));
}
