//! Every message there and back, the vectors of `vectors/`, and bytes that are no frame.

use std::fmt::{Debug, Write as _};
use std::path::PathBuf;
use std::time::Duration;

use magoidb::engine::{
    GroupSpace, Keep, PartitionRetention, PartitionSpace, Picked, Retention, RetentionChange,
    RetentionReport, SnapshotSpan, Snapshots, Space, Time,
};
use magoidb::model::tables::Type;

use super::codec::RowsFrame;
use super::{
    Answer, Code, Column, Execute, Failure, Frame, Frames, MAX_EARLY_FRAME, MAX_FRAME, MAX_PARTS,
    Malformed, Part, ProfileInfo, Request, VERSION, Value, Welcome,
};

const DAYS_90: Keep = Keep::For(Duration::from_secs(90 * 24 * 3600));

/// A snapshot a day, for 180 days, 10 at least.
const DAILY: Snapshots = Snapshots {
    every: Duration::from_secs(24 * 3600),
    keep: Keep::For(Duration::from_secs(180 * 24 * 3600)),
    at_least: 10,
};

/// 60 snapshots, the oldest of them the version 7.
const SPAN: SnapshotSpan = SnapshotSpan {
    count: 60,
    oldest: 7,
    since: Time(1_680_000_000_000),
};

/// Each message with what a vector says of it, its request and its transaction.
type Sent<M> = Vec<(&'static str, u32, u32, M)>;

fn every_value() -> Vec<Value> {
    vec![
        Value::Null,
        Value::Integer(-2),
        Value::Real(1.5),
        Value::text("é"),
        Value::Blob(vec![0, 255]),
        Value::Boolean(false),
        Value::Boolean(true),
    ]
}

fn requests() -> Sent<Request> {
    let execute = Execute {
        sql: "SELECT ?, :a".into(),
        references: true,
        window: 65_536,
        timeout_ms: 5_000,
        positional: every_value(),
        named: vec![(":a".into(), Value::Integer(i64::MAX))],
    };
    let upload = Execute::new("INSERT INTO files VALUES (?)").with([Value::Upload(7)]);
    let update = Execute::new("UPDATE stock SET n = n - 1 WHERE id = ?").with([Value::Integer(7)]);
    let name = || "shop".to_string();
    vec![
        (
            "Hello: version 1, client \"test\"",
            1,
            0,
            Request::Hello {
                version: VERSION,
                client: "test".into(),
            },
        ),
        (
            "Login: profile \"ann\", password \"secret\"",
            2,
            0,
            Request::Login {
                profile: "ann".into(),
                password: "secret".into(),
            },
        ),
        ("Ping", 3, 0, Request::Ping),
        (
            "Begin: database \"shop\"",
            4,
            1,
            Request::Begin { database: name() },
        ),
        (
            "Execute: \"SELECT ?, :a\", references, window 65536, 5000 ms, the parameters NULL, \
             INTEGER -2, REAL 1.5, TEXT \"é\", BLOB 00ff, FALSE, TRUE, and :a INTEGER 2^63-1",
            5,
            1,
            Request::Execute(execute),
        ),
        (
            "Execute: \"INSERT INTO files VALUES (?)\", the upload of request 7",
            6,
            1,
            Request::Execute(upload),
        ),
        (
            "Fetch: of request 5, window 1024",
            8,
            1,
            Request::Fetch {
                of: 5,
                window: 1_024,
            },
        ),
        ("Discard: request 5", 9, 1, Request::Discard { of: 5 }),
        (
            "Upload: database \"shop\"",
            7,
            0,
            Request::Upload { database: name() },
        ),
        ("Data: 010203", 7, 0, Request::Data(vec![1, 2, 3])),
        ("Finish", 7, 0, Request::Finish),
        (
            "Read: reference 3, 1024 bytes from 2^32",
            10,
            1,
            Request::Read {
                id: 3,
                offset: 1 << 32,
                len: 1_024,
            },
        ),
        (
            "Commit",
            11,
            1,
            Request::Commit {
                unless_failed: false,
            },
        ),
        (
            "Commit: only if no statement failed",
            12,
            1,
            Request::Commit {
                unless_failed: true,
            },
        ),
        ("Rollback", 13, 1, Request::Rollback),
        ("Resume", 14, 1, Request::Resume),
        (
            "Batch: Begin \"shop\", Execute an UPDATE with INTEGER 7, Commit",
            15,
            2,
            Request::Batch(vec![
                Part::Begin { database: name() },
                Part::Execute(update),
                Part::Commit {
                    unless_failed: false,
                },
            ]),
        ),
        (
            "Batch: Rollback",
            16,
            2,
            Request::Batch(vec![Part::Rollback]),
        ),
        ("Cancel: request 15", 0, 0, Request::Cancel { of: 15 }),
        (
            "CreateDatabase: \"shop\"",
            17,
            0,
            Request::CreateDatabase { name: name() },
        ),
        (
            "PutProfile: \"bob\", password \"secret\", an administrator, enabled",
            18,
            0,
            Request::PutProfile {
                name: "bob".into(),
                password: Some("secret".into()),
                admin: true,
                enabled: true,
            },
        ),
        (
            "PutProfile: \"bob\", the password kept, no administrator, disabled",
            19,
            0,
            Request::PutProfile {
                name: "bob".into(),
                password: None,
                admin: false,
                enabled: false,
            },
        ),
        (
            "DropProfile: \"bob\"",
            20,
            0,
            Request::DropProfile { name: "bob".into() },
        ),
        ("ListProfiles", 21, 0, Request::ListProfiles),
        ("Stop", 22, 0, Request::Stop),
        ("GetSpace", 23, 0, Request::GetSpace),
        (
            "Retention: of \"shop\", 90 days, 5 versions at least, daily snapshots, applied",
            24,
            0,
            Request::Retention {
                database: Some("shop".into()),
                change: RetentionChange {
                    versions: Some(DAYS_90),
                    at_least: Some(5),
                    snapshots: Some(Some(DAILY)),
                },
                apply: true,
            },
        ),
        (
            "Retention: of every database, for ever, no snapshots, the number as it is, not applied",
            25,
            0,
            Request::Retention {
                database: None,
                change: RetentionChange {
                    versions: Some(Keep::Forever),
                    at_least: None,
                    snapshots: Some(None),
                },
                apply: false,
            },
        ),
        (
            "Retention: of every database, all as it is",
            26,
            0,
            Request::Retention {
                database: None,
                change: RetentionChange::default(),
                apply: false,
            },
        ),
    ]
}

/// The space of a group whose clean-up goes on and of one that a fault has stopped, and the
/// databases `shop` and `old` in them.
fn space() -> Space {
    let group = GroupSpace {
        group: 1,
        line: 40,
        live: 1000,
        old: 200,
        unfinished: 30,
        dead: 4,
        given_back: 5 << 32,
        looked_at: Some(Time(1_700_000_000_000)),
        held_by: Some("block 9 cannot be cleared".into()),
        stopped: None,
    };
    let shop = PartitionSpace {
        name: "shop".into(),
        group: 1,
        head: 300,
        marked: 299,
        live: 1000,
        retention: Retention {
            versions: DAYS_90,
            at_least: 5,
            snapshots: Some(DAILY),
        },
        kept_from: 120,
        since: Time(1_690_000_000_000),
        versions: 90,
        snapshots: SPAN,
    };
    Space {
        partitions: vec![
            shop.clone(),
            PartitionSpace {
                name: "old".into(),
                group: 2,
                retention: Retention::default(),
                kept_from: 0,
                since: Time(0),
                snapshots: SnapshotSpan::default(),
                ..shop
            },
        ],
        groups: vec![
            group.clone(),
            GroupSpace {
                group: 2,
                looked_at: None,
                held_by: None,
                stopped: Some("a block is missing".into()),
                ..group
            },
        ],
    }
}

/// What 90 days leave of `shop`, and, if `later`, of databases made later.
fn retentions(later: bool) -> RetentionReport {
    let retention = Retention {
        versions: DAYS_90,
        at_least: 5,
        snapshots: Some(DAILY),
    };
    RetentionReport {
        partitions: vec![PartitionRetention {
            name: "shop".into(),
            retention,
            picked: Picked {
                cut: 120,
                since: Time(1_690_000_000_000),
                left: 90,
                gone: 60,
                snapshots: SPAN,
            },
        }],
        later: later.then_some(Retention::default()),
    }
}

fn answers() -> Sent<Answer> {
    let mut no_column = Failure::new(Code::NoColumn, "no column \"x\" at byte 7");
    no_column.span = Some((7, 8));
    let conflict = Failure::new(Code::Conflict, "another commit came first")
        .with("table", "stock")
        .ended()
        .retry();
    let expired = Failure::new(Code::Expired, "the data is too old");
    let expired = expired.ended().retry();
    let upload_expired = Failure::new(Code::UploadExpired, "the upload is too old");
    let columns = [
        None,
        Some(Type::Integer),
        Some(Type::Real),
        Some(Type::Text),
        Some(Type::Blob),
        Some(Type::Boolean),
    ];
    let columns = (columns.into_iter().zip("abcdef".chars()))
        .map(|(ty, name)| Column {
            name: name.into(),
            ty,
        })
        .collect();
    let mut second = every_value();
    second[4] = Value::Reference {
        id: 3,
        len: 4 << 30,
    };
    vec![
        (
            "Welcome: version 1, frames of 64 MiB, 32 transactions, 64 requests waiting, results \
             of 64 MiB, uploads 1 MiB ahead and of any length, 4 uploads at once, 64 transactions \
             on the server, 64 MiB of requests waiting, idle transactions 5 minutes and \
             connections 10",
            1,
            0,
            Answer::Welcome(Welcome {
                version: VERSION,
                frame: 64 << 20,
                transactions: 32,
                requests: 64,
                results: 64 << 20,
                ahead: 1 << 20,
                upload: u64::MAX,
                uploads: 4,
                server_transactions: 64,
                request_bytes: 64 << 20,
                idle_transaction: 5 * 60_000,
                idle_connection: 10 * 60_000,
            }),
        ),
        ("Ok", 2, 0, Answer::Ok),
        ("Began", 4, 1, Answer::Began),
        (
            "Columns: a of no type, b INTEGER, c REAL, d TEXT, e BLOB, f BOOLEAN",
            5,
            1,
            Answer::Columns(columns),
        ),
        (
            "Rows: two of seven values: NULL, INTEGER -2, REAL 1.5, TEXT \"é\", BLOB 00ff (in the \
             second, reference 3 to 4 GiB), FALSE, TRUE",
            5,
            1,
            Answer::Rows(vec![every_value(), second]),
        ),
        ("Done: 0 rows changed", 5, 1, Answer::Done { changed: 0 }),
        ("Paused", 5, 1, Answer::Paused),
        ("More: 1 MiB taken", 7, 0, Answer::More { taken: 1 << 20 }),
        ("Uploaded: 4 GiB", 7, 0, Answer::Uploaded { len: 4 << 30 }),
        ("Data: 010203", 10, 1, Answer::Data(vec![1, 2, 3])),
        ("Committed: at 12", 11, 1, Answer::Committed { index: 12 }),
        (
            "Profiles: ann, an administrator, and bob, disabled",
            21,
            0,
            Answer::Profiles(vec![
                ProfileInfo {
                    name: "ann".into(),
                    admin: true,
                    enabled: true,
                },
                ProfileInfo {
                    name: "bob".into(),
                    admin: false,
                    enabled: false,
                },
            ]),
        ),
        (
            "Space: a group held up and one stopped, the databases shop and old",
            23,
            0,
            Answer::Space(space()),
        ),
        (
            "Retentions: shop, 90 versions left and 60 gone",
            24,
            0,
            Answer::Retentions(retentions(false)),
        ),
        (
            "Retentions: shop, and every version of databases made later",
            25,
            0,
            Answer::Retentions(retentions(true)),
        ),
        (
            "Error: NoColumn, its span bytes 7 to 8",
            5,
            1,
            Answer::Error(no_column),
        ),
        (
            "Error: Conflict on the table stock, ended, retry",
            11,
            1,
            Answer::Error(conflict),
        ),
        ("Error: UploadExpired", 9, 3, Answer::Error(upload_expired)),
        (
            "Error: Expired, ended, retry",
            10,
            3,
            Answer::Error(expired),
        ),
        (
            "Ended: Idle",
            0,
            1,
            Answer::Ended(Failure::new(Code::Idle, "no request for 5 minutes").ended()),
        ),
        (
            "Goodbye: Closing",
            0,
            0,
            Answer::Goodbye(Failure::new(Code::Closing, "the server is stopping")),
        ),
    ]
}

/// The frames that `bytes` hold, all of them whole.
fn frames<M>(
    bytes: &[u8],
    decode: fn(&super::Raw<'_>) -> Result<Frame<M>, Malformed>,
) -> Vec<Frame<M>> {
    let mut frames = Frames::default();
    frames.room().extend_from_slice(bytes);
    let mut out = Vec::new();
    while let Some(raw) = frames.next(MAX_FRAME).unwrap() {
        out.push(decode(&raw).unwrap());
    }
    assert!(frames.room().is_empty());
    out
}

/// Each of `sent` there and back, then every frame of it cut at each byte and spoilt at each
/// byte: refused, or read as something else, and no panic. Its vectors' lines.
fn check<M: Debug + PartialEq>(
    sent: Sent<M>,
    encode: fn(&M, u32, u32) -> Vec<u8>,
    decode: fn(&super::Raw<'_>) -> Result<Frame<M>, Malformed>,
) -> String {
    let mut vectors = String::new();
    for (what, request, transaction, message) in sent {
        let bytes = encode(&message, request, transaction);
        let frame = Frame {
            request,
            transaction,
            message,
        };
        assert_eq!(frames(&bytes, decode), [frame], "{what}");
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        writeln!(
            vectors,
            "{what}; request {request}, transaction {transaction}\n{hex}\n"
        )
        .unwrap();
        for cut in 4 + super::HEADER..bytes.len() {
            let mut short = bytes[..cut].to_vec();
            let len = (cut - 4) as u32;
            short[..4].copy_from_slice(&len.to_le_bytes());
            let mut cutter = Frames::default();
            cutter.room().extend_from_slice(&short);
            let raw = cutter.next(MAX_FRAME).unwrap().unwrap();
            assert!(decode(&raw).is_err(), "{what}, cut at {cut}");
        }
        for at in 4..bytes.len() {
            for spoilt in [0, 1, 127, 255, bytes[at] ^ 1, bytes[at] ^ 128] {
                let mut other = bytes.clone();
                other[at] = spoilt;
                let mut cutter = Frames::default();
                cutter.room().extend_from_slice(&other);
                let raw = cutter.next(MAX_FRAME).unwrap().unwrap();
                let _ = decode(&raw);
            }
        }
    }
    vectors
}

/// The frames of `vectors/`, for this crate and for the libraries of other languages. With
/// `VECTORS_BLESS=1` they are written as they are now.
#[test]
fn every_message_goes_there_and_back_as_its_vector_says() {
    let client = check(requests(), Request::encode, Request::decode);
    let server = check(answers(), Answer::encode, Answer::decode);
    for (name, found) in [("client.txt", client), ("server.txt", server)] {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("vectors")
            .join(name);
        if std::env::var_os("VECTORS_BLESS").is_some() {
            std::fs::write(&path, &found).unwrap();
        }
        let kept = std::fs::read_to_string(&path)
            .unwrap()
            .replace("\r\n", "\n");
        assert_eq!(kept, found, "{name}");
    }
}

#[test]
fn frames_come_whole_however_they_are_cut() {
    let sent = requests();
    let bytes: Vec<u8> = (sent.iter())
        .flat_map(|(_, request, transaction, message)| message.encode(*request, *transaction))
        .collect();
    for piece in [1, 2, 3, 7, 13, 64, 1_000, bytes.len()] {
        let mut frames = Frames::default();
        let mut found = Vec::new();
        for piece in bytes.chunks(piece) {
            frames.room().extend_from_slice(piece);
            while let Some(raw) = frames.next(MAX_FRAME).unwrap() {
                found.push(Request::decode(&raw).unwrap().message);
            }
        }
        assert!(found.iter().eq(sent.iter().map(|(_, _, _, m)| m)));
    }
}

/// A frame whose body is `body`.
fn raw(kind: u8, body: &[u8]) -> super::Raw<'_> {
    super::Raw {
        kind,
        request: 1,
        transaction: 1,
        body,
    }
}

#[test]
fn a_length_that_lies_is_refused_before_anything_is_held() {
    let begins = |len: u32, most: usize| {
        let mut frames = Frames::default();
        frames.room().extend_from_slice(&len.to_le_bytes());
        frames.next(most).map(|frame| frame.is_some())
    };
    assert_eq!(begins(MAX_FRAME as u32, MAX_FRAME), Ok(false));
    assert!(begins(MAX_FRAME as u32 + 1, MAX_FRAME).is_err());
    assert!(begins(u32::MAX, MAX_FRAME).is_err());
    assert!(begins(MAX_EARLY_FRAME as u32 + 1, MAX_EARLY_FRAME).is_err());
    assert!(begins(8, MAX_FRAME).is_err());
    assert!(begins(0, MAX_FRAME).is_err());
    // Data, its length more than there is; a batch, its count more than there is or may be.
    let lies = u32::MAX.to_le_bytes();
    assert!(Request::decode(&raw(9, &lies)).is_err());
    assert!(Request::decode(&raw(15, &lies)).is_err());
    let count = MAX_PARTS + 1;
    let mut batch = (count as u32).to_le_bytes().to_vec();
    batch.resize(4 + count, 13);
    assert_eq!(
        Request::decode(&raw(15, &batch)),
        Err(Malformed("a batch of too many parts"))
    );
    // Rows of 2^32 - 1 columns, and of none.
    let mut rows = [0xFF; 8];
    assert!(Answer::decode(&raw(132, &rows)).is_err());
    rows[4..].fill(0);
    assert!(Answer::decode(&raw(132, &rows)).is_err());
}

/// More NULLs than a frame may hold, a byte each.
#[test]
fn too_many_values_are_refused() {
    let count = super::MAX_VALUES + 1;
    let many = Execute::new("").with((0..count).map(|_| Value::Null));
    let bytes = Request::Execute(many).encode(1, 1);
    let body = &bytes[4 + super::HEADER..];
    assert_eq!(
        Request::decode(&raw(5, body)),
        Err(Malformed("too many values"))
    );
}

#[test]
fn random_bytes_are_refused_or_read_and_never_panic() {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut random = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for _ in 0..200_000 {
        let len = (random() % 40) as usize;
        let body: Vec<u8> = (0..len)
            .map(|_| match random() % 3 {
                0 => 0,
                1 => (random() % 8) as u8,
                _ => random() as u8,
            })
            .collect();
        let kind = random() as u8;
        let _ = Request::decode(&raw(kind, &body));
        let _ = Answer::decode(&raw(kind, &body));
    }
}

#[test]
fn a_frame_of_rows_is_the_message_and_knows_its_length() {
    let mut frame = RowsFrame::new(5, 1);
    assert!(frame.is_empty());
    let rows = vec![every_value(), every_value()];
    for row in &rows {
        frame.push(row);
    }
    let len = frame.len();
    let bytes = frame.end();
    assert_eq!(bytes.len(), 4 + len);
    assert_eq!(bytes, Answer::Rows(rows).encode(5, 1));
    // As long as it says a value is.
    let of = |value: magoidb::model::tables::Value| {
        let len = super::encoded_len(&value);
        let mut frame = RowsFrame::new(1, 1);
        let empty = frame.len();
        frame.push(&[Value::of(value, |_| 0)]);
        assert_eq!(frame.len() - empty, len);
    };
    use magoidb::model::tables::Value as Stored;
    for value in [
        Stored::Null,
        Stored::Integer(1),
        Stored::Real(1.0),
        Stored::text("é"),
        Stored::blob([1, 2, 3]),
        Stored::Boolean(true),
    ] {
        of(value);
    }
}

#[test]
fn each_code_has_a_number_of_its_own() {
    for code in Code::ALL {
        assert_eq!(Code::from_u16(*code as u16), Some(*code));
    }
    assert!(Code::ALL.is_sorted());
    assert_eq!(Code::from_u16(0), None);
}
