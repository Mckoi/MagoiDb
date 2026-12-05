//! Bases: unknown ones, a full queue, and bases too old.

use std::time::Duration;

use super::support::{
    Session, cluster, cluster_setup, create, locate, raw_commit, replies_within, tell,
};
use crate::block_store::BlockKey;
use crate::model::named;
use crate::partition::{CommitError, CommitRejection, Head};
use crate::test_support::ask;
use crate::transport::sim::SimConfig;
use crate::wire::Message;

#[test]
fn unknown_bases_and_a_full_queue() {
    let mut c = cluster_setup("unknown_and_busy", SimConfig::default(), 1, |c| {
        c.partition_config.max_queue = 1;
    });
    create(&mut c, "db", "head-only");
    let probe = c.endpoint();
    let (pid, epoch, primary) = locate(&probe, "db");
    let target = (pid, epoch);
    let a = Session::new(&mut c, "db");
    let root = Some(BlockKey::from_u128(9));
    let unknown = |reply: Message| {
        matches!(
            reply,
            Message::CommitRejected {
                reason: CommitRejection::UnknownBase,
                ..
            }
        )
    };
    // Past the head, and an entry with another root.
    let past = Head {
        index: a.head.index + 1,
        root: None,
    };
    assert!(unknown(ask(
        &probe,
        primary,
        raw_commit(target, 1, past, root)
    )));
    let wrong = Head {
        index: a.head.index,
        root: Some(BlockKey::from_u128(1)),
    };
    assert!(unknown(ask(
        &probe,
        primary,
        raw_commit(target, 2, wrong, root)
    )));

    // Three at once: one is evaluated, one waits, and the third finds the queue full.
    for seq in 3..6 {
        let root = Some(BlockKey::from_u128(u128::from(seq)));
        tell(
            &probe,
            primary,
            u64::from(seq),
            &raw_commit(target, seq, a.head, root),
        );
    }
    let mut replies = replies_within(&probe, Duration::from_millis(300));
    replies.sort_by_key(|(r, _)| *r);
    let reasons: Vec<Option<CommitRejection>> = replies
        .iter()
        .map(|(_, m)| match m {
            Message::CommitRejected { reason, .. } => Some(reason.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        reasons,
        [
            None,
            Some(CommitRejection::Stale),
            Some(CommitRejection::Busy)
        ]
    );
    // Busy is not a final answer: sent again, it is evaluated.
    let again = ask(&probe, primary, raw_commit(target, 5, a.head, root));
    assert!(matches!(
        again,
        Message::CommitRejected {
            reason: CommitRejection::Stale,
            ..
        }
    ));
}

/// A base is limited by how long it has been out of date, not by how many commits
/// have passed it.
#[test]
fn bases_too_old_by_time_and_not_by_count() {
    let mut c = cluster("base_too_old", 1);
    create(&mut c, "db", named::KIND);
    let mut a = Session::new(&mut c, "db");
    let mut b = Session::new(&mut c, "db");
    let first = a.head;
    // Many commits in a short time.
    for n in 0..20u8 {
        a.commit(&[(1, &[n + 1; 3])]).unwrap();
    }
    // B's base is twenty commits old, but not old in time.
    b.commit(&[(2, b"b")]).unwrap();
    assert_ne!(b.head.index, first.index);

    // An old head that nothing has passed is fine.
    c.network.run_for(Duration::from_secs(8));
    a.refresh();
    let base = a.head;
    a.commit(&[(3, b"c")]).unwrap();
    // A base passed long ago is not.
    c.network.run_for(Duration::from_secs(6));
    b.head = base;
    b.tree.reopen(base.root);
    let rejected = b.commit(&[(4, b"d")]);
    assert!(
        matches!(
            rejected,
            Err(CommitError::Rejected {
                reason: CommitRejection::BaseTooOld,
                ..
            })
        ),
        "{rejected:?}"
    );
}

/// After a change of primary, the new primary counts every earlier entry as
/// committed when it took over.
#[test]
fn a_base_from_before_a_change_of_primary_lives_until_max_base_age_after_it() {
    let mut c = cluster("base_age_failover", 3);
    create(&mut c, "db", named::KIND);
    let probe = c.endpoint();
    let mut a = Session::new(&mut c, "db");
    let mut b = Session::new(&mut c, "db");
    let old = a.head;
    a.commit(&[(1, b"a")]).unwrap();
    // Four seconds out of date, then the primary stops.
    c.network.run_for(Duration::from_secs(4));
    let (_, _, primary) = locate(&probe, "db");
    let i = c
        .partition_servers
        .iter()
        .position(|&s| s == primary)
        .unwrap();
    c.stop_partition_server(i);
    c.network.run_for(Duration::from_secs(2));
    let (_, epoch, new_primary) = locate(&probe, "db");
    assert_eq!(epoch, 2);
    assert_ne!(new_primary, primary);
    // Six seconds out of date, and accepted.
    b.commit(&[(2, b"b")]).unwrap();
    // Until five seconds after the takeover.
    c.network.run_for(Duration::from_millis(5500));
    b.head = old;
    b.tree.reopen(old.root);
    let rejected = b.commit(&[(3, b"c")]);
    assert!(
        matches!(
            rejected,
            Err(CommitError::Rejected {
                reason: CommitRejection::BaseTooOld,
                ..
            })
        ),
        "{rejected:?}"
    );
}

/// A base passed long ago stays too old after later commits. The primary keeps one
/// time for each span of a thousandth of `max_base_age`, and drops those older than
/// it, but the last of them: the first change after the base, six seconds old, is
/// kept, though a commit since came after it.
#[test]
fn a_base_passed_long_ago_stays_too_old_after_later_commits() {
    let mut c = cluster("base_too_old_later", 1);
    create(&mut c, "db", named::KIND);
    let mut a = Session::new(&mut c, "db");
    let mut b = Session::new(&mut c, "db");
    a.commit(&[(1, b"a")]).unwrap();
    c.network.run_for(Duration::from_secs(6));
    a.commit(&[(2, b"b")]).unwrap();
    let rejected = b.commit(&[(3, b"c")]);
    assert!(
        matches!(
            rejected,
            Err(CommitError::Rejected {
                reason: CommitRejection::BaseTooOld,
                ..
            })
        ),
        "{rejected:?}"
    );
}
