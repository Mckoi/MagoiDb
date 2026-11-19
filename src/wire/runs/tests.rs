//! Tests of id runs and the pieces they are sent in.

use std::collections::BTreeSet;

use super::*;

fn id(client: u32, seq: u32) -> u64 {
    (u64::from(client) << 32) | u64::from(seq)
}

#[test]
fn runs_round_trip_ids() {
    let ids = vec![
        id(1, 0),
        id(1, 1),
        id(1, 2),
        id(1, 4),
        id(2, 0),
        id(3, 7),
        id(3, 8),
    ];
    let runs = runs_from_ids(ids.iter().copied());
    assert_eq!(
        runs,
        vec![
            Run {
                client_id: 1,
                first_seq: 0,
                count: 3
            },
            Run {
                client_id: 1,
                first_seq: 4,
                count: 1
            },
            Run {
                client_id: 2,
                first_seq: 0,
                count: 1
            },
            Run {
                client_id: 3,
                first_seq: 7,
                count: 2
            },
        ]
    );
    assert_eq!(ids_of(&runs).collect::<Vec<_>>(), ids);
    assert_eq!(count_of(&runs), 7);
    assert!(runs_from_ids([]).is_empty());
}

#[test]
fn a_run_does_not_cross_clients() {
    let runs = runs_from_ids([id(1, u32::MAX), id(2, 0)]);
    assert_eq!(runs.len(), 2);
    assert_eq!(
        ids_of(&runs).collect::<Vec<_>>(),
        [id(1, u32::MAX), id(2, 0)]
    );
}

#[test]
fn pieces_gather_in_any_order() {
    let runs: Vec<Run> = (0..10)
        .map(|n| Run {
            client_id: n,
            first_seq: 0,
            count: n + 1,
        })
        .collect();
    let mut cut = pieces(&runs);
    assert_eq!(cut.len(), 4);
    cut.reverse();
    let mut gathered = Pieces::default();
    for (n, piece) in cut.iter().enumerate() {
        assert_eq!(gathered.complete(), None, "after {n} pieces");
        gathered.add(piece.clone());
        gathered.add(piece.clone());
    }
    assert_eq!(gathered.complete(), Some(runs));

    let mut empty = Pieces::default();
    assert_eq!(empty.complete(), None);
    for piece in pieces(&[]) {
        empty.add(piece);
    }
    assert_eq!(empty.complete(), Some(Vec::new()));
}

#[test]
fn a_union_merges_runs_without_listing_ids() {
    let run = |client_id, first_seq, count| Run {
        client_id,
        first_seq,
        count,
    };
    let a = vec![run(1, 0, 4), run(1, 10, 2), run(3, 0, 1)];
    let b = vec![
        run(1, 2, 5),
        run(1, 7, 1),
        run(2, 5, 1),
        run(3, u32::MAX, 1),
    ];
    let c = vec![run(1, 12, 1), run(3, 1, 3)];
    let expected: BTreeSet<u64> = [&a, &b, &c].into_iter().flat_map(|l| ids_of(l)).collect();
    let union = union_of([a.as_slice(), &b, &c]);
    assert_eq!(union, runs_from_ids(expected));
    assert!(union_of([]).is_empty());

    // A run of four billion ids costs no more than any other.
    let huge = vec![run(7, 0, u32::MAX)];
    assert_eq!(union_of([huge.as_slice(), &huge]), huge);
}

#[test]
fn a_list_with_too_many_ids_never_completes() {
    let mut runs: Vec<Run> = (0..3)
        .map(|n| Run {
            client_id: n,
            first_seq: 0,
            count: (MAX_LIST_IDS / 3) as u32,
        })
        .collect();
    let mut gathered = Pieces::default();
    for piece in pieces(&runs) {
        gathered.add(piece);
    }
    assert_eq!(gathered.complete(), Some(runs.clone()));

    runs[0].count += 2;
    let mut gathered = Pieces::default();
    for piece in pieces(&runs) {
        gathered.add(piece);
    }
    assert_eq!(gathered.complete(), None);

    // A piece claiming a huge list reserves nothing for it.
    let mut gathered = Pieces::default();
    gathered.add(Piece {
        fingerprint: 0,
        offset: 0,
        total: u32::MAX,
        runs: vec![runs[1]],
    });
    assert_eq!(gathered.complete(), None);
}

#[test]
fn pieces_of_another_list_start_again() {
    let a: Vec<Run> = (0..5)
        .map(|n| Run {
            client_id: n,
            first_seq: 0,
            count: 1,
        })
        .collect();
    let mut b = a.clone();
    b[4].count = 2;
    let (pa, pb) = (pieces(&a), pieces(&b));
    let mut gathered = Pieces::default();
    gathered.add(pa[0].clone());
    gathered.add(pb[1].clone());
    assert_eq!(gathered.complete(), None);
    gathered.add(pb[0].clone());
    assert_eq!(gathered.complete(), Some(b));
}
