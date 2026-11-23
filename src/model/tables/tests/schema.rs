//! Schemas: definitions refused, column ids, the encoding read back as written and
//! refused when it does not read, and the set of collations.

use std::cmp::Ordering;

use crate::model::tables::schema::Schema;
use crate::model::tables::{
    Collations, Column, DEFAULT_COLLATION, Error, Index, TableDef, Type, Value,
};
use crate::test_support::Rng;

fn define(name: &str, columns: &[Column]) -> Result<Schema, Error> {
    Schema::define(
        &TableDef {
            name,
            columns,
            indexes: &[],
        },
        &Collations::new(),
    )
}

#[test]
fn definitions_that_are_not_one_are_refused() {
    let ok = [Column::new("a", Type::Integer)];
    assert!(define("t", &ok).is_ok());
    assert!(matches!(define("", &ok), Err(Error::BadDefinition(_))));
    assert!(matches!(
        define(&"t".repeat(256), &ok),
        Err(Error::BadDefinition(_))
    ));
    assert!(define(&"t".repeat(255), &ok).is_ok());
    assert!(matches!(define("t", &[]), Err(Error::BadDefinition(_))));
    assert!(matches!(
        define("t", &[Column::new("", Type::Integer)]),
        Err(Error::BadDefinition(_))
    ));
    let twice = [
        Column::new("a", Type::Integer),
        Column::new("a", Type::Text),
    ];
    assert!(matches!(define("t", &twice), Err(Error::DuplicateColumn(name)) if name == "a"));
    let unknown = [Column::new("a", Type::Text).collate("klingon")];
    assert!(matches!(define("t", &unknown), Err(Error::NoCollation(name)) if name == "klingon"));
    let not_text = [Column::new("a", Type::Blob).collate("binary")];
    assert!(matches!(
        define("t", &not_text),
        Err(Error::BadDefinition(_))
    ));
    // A row of NULLs must fit, its null bits escaped: 10 + 5 + 2 + 2 * 503 bytes is
    // the most.
    let many: Vec<Column> = (0..4024)
        .map(|i| Column::new(format!("c{i}"), Type::Boolean))
        .collect();
    assert!(define("t", &many).is_ok());
    let more: Vec<Column> = (0..4025)
        .map(|i| Column::new(format!("c{i}"), Type::Boolean))
        .collect();
    assert!(matches!(define("t", &more), Err(Error::BadDefinition(_))));
    // The smallest row the columns allow must fit too: NOT NULL BOOLEANs take a byte
    // each beside their null bits, 10 + 5 + 2 + 112 + 895 = 1,024 bytes at most.
    let flags = |n: usize| -> Vec<Column> {
        (0..n)
            .map(|i| Column::new(format!("c{i}"), Type::Boolean).not_null())
            .collect()
    };
    assert!(define("t", &flags(895)).is_ok());
    assert!(matches!(
        define("t", &flags(896)),
        Err(Error::BadDefinition(_))
    ));
    // A collation's name is 1 to 255 bytes, like every other name.
    let set = Collations::new()
        .with("", crate::collections::Bytewise)
        .with("c".repeat(256), crate::collections::Bytewise);
    for name in [String::new(), "c".repeat(256)] {
        let def = TableDef {
            name: "t",
            columns: &[Column::new("a", Type::Text).collate(name)],
            indexes: &[],
        };
        assert!(matches!(
            Schema::define(&def, &set),
            Err(Error::BadDefinition(_))
        ));
    }
}

#[test]
fn a_schema_reads_back_as_written() {
    let mut rng = Rng::new(21);
    let types = [
        Type::Integer,
        Type::Real,
        Type::Text,
        Type::Blob,
        Type::Boolean,
    ];
    for _ in 0..200 {
        let n = 1 + rng.below(30) as usize;
        let columns: Vec<Column> = (0..n)
            .map(|i| {
                let ty = types[rng.below(5) as usize];
                let mut column = Column::new(format!("col é {i}"), ty);
                if rng.one_in(2) {
                    column = column.not_null();
                }
                if ty == Type::Text && rng.one_in(2) {
                    column = column.collate("nocase");
                }
                column
            })
            .collect();
        let schema = define(&format!("table {}", rng.next()), &columns).unwrap();
        let ids: Vec<u16> = (0..n).map(|i| schema.id_of(i)).collect();
        assert_eq!(ids, (1..=n as u16).collect::<Vec<_>>());
        assert_eq!(usize::from(schema.next_column), n + 1);
        assert_eq!(schema.next_index, 1);
        for (given, stored) in columns.iter().zip(&schema.live) {
            assert_eq!(given.name(), stored.name());
            assert_eq!(given.is_nullable(), stored.is_nullable());
            let expected = match (given.ty(), given.collation()) {
                (Type::Text, None) => Some(DEFAULT_COLLATION),
                (_, collation) => collation,
            };
            assert_eq!(stored.collation(), expected);
        }
        let bytes = schema.encode();
        assert_eq!(Schema::decode(&bytes), Some(schema.clone()));
        // Cut short, or with a byte more, it does not read.
        assert_eq!(Schema::decode(&bytes[..bytes.len() - 1]), None);
        let mut long = bytes.clone();
        long.push(0);
        assert_eq!(Schema::decode(&long), None);
    }
}

/// The constraint mark: on a primary key and a unique key, not on an index made unique;
/// stored as the index's flag 8, and refused on an index that is not unique, and
/// missing from a primary key.
#[test]
fn the_constraint_mark() {
    let key = Index::unique_key("UKEY", &["b"]);
    assert!(key.is_unique() && key.is_constraint() && !key.is_primary());
    let pk = Index::primary("PKEY", &["a"]);
    assert!(pk.is_unique() && pk.is_constraint() && pk.is_primary());
    let unique = Index::new("UNIQ", &["c"]).unique();
    assert!(unique.is_unique() && !unique.is_constraint());
    assert!(!Index::new("PLAIN", &["c"]).is_constraint());

    let schema = Schema::define(
        &TableDef {
            name: "t",
            columns: &[
                Column::new("a", Type::Integer).not_null(),
                Column::new("b", Type::Integer),
                Column::new("c", Type::Text),
            ],
            indexes: &[pk, key, unique, Index::new("PLAIN", &["c"])],
        },
        &Collations::new(),
    )
    .unwrap();
    let bytes = schema.encode();
    let decoded = Schema::decode(&bytes).unwrap();
    assert_eq!(decoded, schema);
    let marks: Vec<bool> = decoded
        .indexes
        .iter()
        .map(|i| i.def.is_constraint())
        .collect();
    assert_eq!(marks, [true, true, false, false]);
    // An index's flags are the byte before its name's length.
    let flags_of = |name: &str| {
        let at = bytes
            .windows(name.len())
            .position(|w| w == name.as_bytes())
            .unwrap();
        at - 2
    };
    let with = |name: &str, flags: u8| {
        let mut b = bytes.clone();
        b[flags_of(name)] = flags;
        Schema::decode(&b)
    };
    // 1 unique, 2 primary, 4 a prefix, 8 the mark.
    assert_eq!(bytes[flags_of("PKEY")], 1 | 2 | 4 | 8);
    assert_eq!(bytes[flags_of("UKEY")], 1 | 4 | 8);
    assert_eq!(bytes[flags_of("UNIQ")], 1);
    assert_eq!(bytes[flags_of("PLAIN")], 0);
    // The mark on a unique index reads; on one that is not unique it does not.
    assert!(with("UNIQ", 1 | 8).unwrap().indexes[2].def.is_constraint());
    assert_eq!(with("PLAIN", 8), None);
    // A primary key without the mark, and a flag past the mark, do not read.
    assert_eq!(with("PKEY", 1 | 2 | 4), None);
    assert_eq!(with("PLAIN", 16), None);
}

#[test]
fn schemas_that_do_not_read_are_refused() {
    let schema = define(
        "t",
        &[
            Column::new("a", Type::Text),
            Column::new("b", Type::Integer),
        ],
    )
    .unwrap();
    let bytes = schema.encode();
    // [layout][next column 2][next index 2][1 "t"][count 2] then column a: [id 2][type]..
    let mut layout = bytes.clone();
    layout[0] = 1;
    assert_eq!(Schema::decode(&layout), None);
    let mut ty = bytes.clone();
    ty[11] = 9;
    assert_eq!(Schema::decode(&ty), None);
    // A flag no column has.
    let mut flags = bytes.clone();
    flags[12] = 8;
    assert_eq!(Schema::decode(&flags), None);
    // An INTEGER column with a collation; a name that is not UTF-8.
    let mut collated = bytes.clone();
    collated[11] = 0;
    assert_eq!(Schema::decode(&collated), None);
    let mut utf8 = bytes.clone();
    assert_eq!(utf8[6], b't');
    utf8[6] = 0xC0;
    assert_eq!(Schema::decode(&utf8), None);
    // A TEXT column with no collation.
    let int = define("t", &[Column::new("a", Type::Integer)])
        .unwrap()
        .encode();
    let mut uncollated = int.clone();
    uncollated[11] = 2;
    assert_eq!(Schema::decode(&uncollated), None);
}

#[test]
fn rows_are_checked_against_the_schema() {
    let schema = define(
        "t",
        &[
            Column::new("a", Type::Integer).not_null(),
            Column::new("b", Type::Text),
        ],
    )
    .unwrap();
    assert!(schema.check_row(&[Value::Integer(1), Value::Null]).is_ok());
    assert!(matches!(
        schema.check_row(&[Value::Null, Value::Null]),
        Err(Error::NotNull(name)) if name == "a"
    ));
    assert!(matches!(
        schema.check_row(&[Value::Integer(1), Value::Integer(2)]),
        Err(Error::WrongValue {
            column: 2,
            expected: Type::Text
        })
    ));
    assert!(matches!(
        schema.check_row(&[Value::Integer(1)]),
        Err(Error::ColumnCount {
            given: 1,
            expected: 2
        })
    ));
    assert_eq!(schema.position("b"), Some(1));
    assert_eq!(schema.position("c"), None);
}

#[test]
fn collations_are_found_by_name() {
    let set = Collations::new().with("reverse", |a: &str, b: &str| b.cmp(a));
    assert_eq!(
        set.names().collect::<Vec<_>>(),
        ["binary", "nocase", "reverse"]
    );
    assert_eq!(set.get("binary").unwrap().compare("B", "a"), Ordering::Less);
    assert_eq!(
        set.get("nocase").unwrap().compare("B", "a"),
        Ordering::Greater
    );
    assert_eq!(
        set.get("nocase").unwrap().compare("A", "a"),
        Ordering::Equal
    );
    assert_eq!(
        set.get("reverse").unwrap().compare("a", "b"),
        Ordering::Greater
    );
    assert!(set.get("other").is_none());
    let schema = Schema::define(
        &TableDef {
            name: "t",
            columns: &[Column::new("a", Type::Text).collate("reverse")],
            indexes: &[],
        },
        &set,
    );
    assert!(schema.is_ok());
    assert_eq!(format!("{set:?}"), r#"{"binary", "nocase", "reverse"}"#);
}

/// A schema with dropped columns and fill values of every type reads back as written:
/// the flags, the fill values and the live columns worked out again.
#[test]
fn slots_and_fill_values_read_back_as_written() {
    let set = Collations::new();
    let mut rng = Rng::new(31);
    let types = [
        Type::Integer,
        Type::Real,
        Type::Text,
        Type::Blob,
        Type::Boolean,
    ];
    for _ in 0..100 {
        let mut schema = define("t", &[Column::new("first", Type::Integer)]).unwrap();
        for i in 0..1 + rng.below(12) {
            let ty = types[rng.below(5) as usize];
            let mut column = Column::new(format!("c{i}"), ty);
            let fill = if rng.one_in(3) {
                Value::Null
            } else {
                super::support::value(&mut rng, ty, false)
            };
            let fill = match fill.string_bytes() {
                Some(b) if b.len() > 255 => Value::Null,
                _ => fill,
            };
            if !fill.is_null() && rng.one_in(2) {
                column = column.not_null();
            }
            schema = schema.with_column(&column, &fill, &set).unwrap();
            if rng.one_in(3) {
                schema = schema.without_column(&format!("c{i}")).unwrap();
            }
        }
        let bytes = schema.encode();
        let read = Schema::decode(&bytes).unwrap();
        assert_eq!(read, schema);
        assert_eq!(
            read.live.len(),
            read.slots.iter().filter(|s| !s.dropped).count()
        );
        for (column, &slot) in read.live.iter().zip(&read.live_slots) {
            assert_eq!(*column, read.slots[slot].column);
            assert!(!read.slots[slot].dropped);
        }
        assert_eq!(usize::from(read.next_column), read.slots.len() + 1);
    }
}

/// What `decode` refuses of slots: a column whose id is not its slot's, a next column id
/// that is not one past the last slot, a fill value that does not read as its column's
/// type or is large, and an index that names a dropped column.
#[test]
fn slots_that_do_not_read_are_refused() {
    let set = Collations::new();
    let schema = define("t", &[Column::new("a", Type::Integer)])
        .unwrap()
        .with_column(
            &Column::new("b", Type::Boolean).not_null(),
            &Value::Boolean(true),
            &set,
        )
        .unwrap();
    let bytes = schema.encode();
    assert_eq!(Schema::decode(&bytes), Some(schema.clone()));
    // [layout][next column 2][next index 2][1 "t"][count 2], column a at 9:
    // [id 2][type][flags][1 "a"][0], then column b at 16: [id 2][type][flags][1 "b"][0]
    // [fill].
    assert_eq!(&bytes[16..18], &[0, 2]);
    let mut id = bytes.clone();
    id[17] = 3;
    assert_eq!(Schema::decode(&id), None);
    let mut next = bytes.clone();
    next[2] = 4;
    assert_eq!(Schema::decode(&next), None);
    // The fill value of b, a BOOLEAN, is the last byte before the index count.
    let at = bytes.len() - 3;
    assert_eq!(bytes[at], 1);
    let mut boolean = bytes.clone();
    boolean[at] = 2;
    assert_eq!(Schema::decode(&boolean), None);
    // A TEXT fill value that is the large mark.
    let text = define("t", &[Column::new("a", Type::Integer)])
        .unwrap()
        .with_column(&Column::new("s", Type::Text), &Value::text("x"), &set)
        .unwrap()
        .encode();
    let at = text.len() - 4;
    assert_eq!(&text[at..at + 2], &[0x82, b'x']);
    let mut large = text[..at].to_vec();
    large.push(0x80);
    large.extend_from_slice(&[0, 0]);
    assert_eq!(Schema::decode(&large), None);
    // An index naming a dropped column: the schema with the column dropped, and the
    // index's bytes of the schema before.
    let indexed = Schema::define(
        &TableDef {
            name: "t",
            columns: &[
                Column::new("a", Type::Integer),
                Column::new("b", Type::Integer),
            ],
            indexes: &[crate::model::tables::Index::new("ix", &["b"])],
        },
        &set,
    )
    .unwrap();
    let mut dropped = indexed.clone();
    dropped.slots[1].dropped = true;
    assert!(Schema::decode(&dropped.encode()).is_none());
}

/// A table has 4,024 slots over its life, dropped ones counted, and a dropped column's
/// name can be given to a new column, which gets a new slot.
#[test]
fn slots_are_never_given_back_and_names_are() {
    let set = Collations::new();
    let mut schema = define("t", &[Column::new("keep", Type::Integer)]).unwrap();
    for i in 1..4024 {
        schema = schema
            .with_column(&Column::new("c", Type::Boolean), &Value::Null, &set)
            .unwrap();
        assert_eq!(schema.position("c"), Some(i));
        if i < 4023 {
            schema = schema.without_column("c").unwrap();
        }
    }
    assert_eq!(schema.slots.len(), 4024);
    assert_eq!(schema.live.len(), 2);
    assert!(matches!(
        schema.with_column(&Column::new("d", Type::Boolean), &Value::Null, &set),
        Err(Error::BadDefinition(_))
    ));
    assert!(Schema::decode(&schema.encode()).is_some());
}
