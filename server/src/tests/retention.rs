//! What an administrator asks of the system's space and of its old versions, and what a
//! transaction is told whose version is gone.

use std::time::Duration;

use magoidb::engine::{Keep, Retention, RetentionChange};

use super::support::{Served, code, config, failure, serve, serve_on, system, until};
use crate::protocol::{Code, Execute};

const DAY: Duration = Duration::from_secs(24 * 3600);

/// The requests on a running server. A change is only described until it is to be applied. With
/// no database named it holds for every one, the server's own too, and for those made later.
#[test]
fn retention_is_told_and_changed() {
    let served = serve("retention");
    let mut client = served.client();
    let space = client.space().unwrap();
    assert_eq!(space, served.server().inner.engine.space().unwrap());

    let change = RetentionChange {
        versions: Some(Keep::For(90 * DAY)),
        at_least: None,
        snapshots: Some("1d:180d".parse().ok()),
    };
    let changed = change.of(Retention::default());
    let told = client.retention(None, change, false).unwrap();
    let names: Vec<_> = told.partitions.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["_server", "shop"]);
    assert!(told.partitions.iter().all(|p| p.retention == changed));
    assert_eq!(told.later, Some(changed));
    let none = RetentionChange::default();
    let now = client.retention(None, none, true).unwrap();
    assert!((now.partitions.iter()).all(|p| p.retention == Retention::default()));

    let one = client.retention(Some("shop"), change, true).unwrap();
    assert_eq!((one.partitions.len(), one.later), (1, None));
    let now = client.retention(None, none, false).unwrap();
    let retentions: Vec<_> = now.partitions.iter().map(|p| p.retention).collect();
    assert_eq!(retentions, [Retention::default(), changed]);
    assert_eq!(now.later, Some(Retention::default()));
    client.retention(None, change, true).unwrap();
    client
        .ask(
            0,
            &crate::protocol::Request::CreateDatabase { name: "new".into() },
        )
        .unwrap();
    let now = client.retention(None, none, false).unwrap();
    assert_eq!(now.partitions.len(), 3);
    assert!(now.partitions.iter().all(|p| p.retention == changed));

    let short = RetentionChange {
        versions: Some(Keep::For(DAY / 2)),
        ..RetentionChange::default()
    };
    let close = RetentionChange {
        snapshots: Some("30m:9d".parse().ok()),
        ..RetentionChange::default()
    };
    for database in [None, Some("shop")] {
        for apply in [false, true] {
            let refused = failure(client.retention(database, short, apply));
            assert_eq!(refused.code, Code::WindowTooShort, "{refused}");
            assert!(refused.text.contains("24 hours"), "{refused}");
            let refused = failure(client.retention(database, close, apply));
            assert_eq!(refused.code, Code::SnapshotsTooClose, "{refused}");
        }
    }
    let refused = client.retention(Some("none"), change, false);
    assert_eq!(code(refused), (Code::NoDatabase, false));
}

/// A transaction stays open while its version goes. Its next read says so, and that the same
/// again may do better. A new transaction reads what there is.
#[test]
fn a_transaction_whose_version_is_gone_is_told() {
    let quick = Duration::from_millis(200);
    let mut system = system();
    system.reclaim.unfinished_for = quick;
    system.reclaim.sweep_every = quick;
    system.reclaim.look_every = quick;
    system.reclaim.expire_every = quick;
    system.lookup.max_open_age = quick;
    system.lookup.line_every = quick;
    system.partition_server.max_base_age = quick;
    // The server's cache would still have what the storage has not.
    system.settings.block_client.cache_budget = 0;
    let served: Served = serve_on("retention_gone", system, config());
    let mut client = served.client();
    let old = client.begin("shop").unwrap();
    let count = || Execute::new("SELECT count(*), sum(n) FROM t");
    client.execute(old, count()).unwrap();
    let change = RetentionChange {
        versions: Some(Keep::For(Duration::from_secs(1))),
        at_least: Some(1),
        snapshots: None,
    };
    client.retention(Some("shop"), change, true).unwrap();
    let mut gone = None;
    until("the version is gone", || {
        let tx = client.begin("shop").unwrap();
        let update = Execute::new("UPDATE t SET n = n + 1");
        client.execute(tx, update).unwrap();
        client.commit(tx).unwrap();
        gone = client.execute(old, count()).err();
        gone.is_some()
    });
    let gone = failure(Err::<(), _>(gone.unwrap()));
    assert_eq!(
        (gone.code, gone.retry, gone.ended),
        (Code::Reclaimed, true, false)
    );
    let new = client.begin("shop").unwrap();
    client.execute(new, count()).unwrap();
}
