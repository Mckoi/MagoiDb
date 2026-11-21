//! Schemas: definitions refused, column ids, the encoding read back as written and
//! refused when it does not read, and the set of collations.

use std::cmp::Ordering;

use crate::model::tables::schema::Schema;
use crate::model::tables::{Collations, Column, DEFAULT_COLLATION, Error, TableDef, Type, Value};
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
    // A row of NULLs must fit, its null bits escaped: 10 + 5 + 2 * 504 bytes is the
    // most.
    let many: Vec<Column> = (0..4032)
        .map(|i| Column::new(format!("c{i}"), Type::Boolean))
        .collect();
    assert!(define("t", &many).is_ok());
    let more: Vec<Column> = (0..4033)
        .map(|i| Column::new(format!("c{i}"), Type::Boolean))
        .collect();
    assert!(matches!(define("t", &more), Err(Error::BadDefinition(_))));
    // The smallest row the columns allow must fit too: NOT NULL BOOLEANs take a byte
    // each beside their null bits, 10 + 5 + 112 + 896 = 1,023 bytes at most.
    let flags = |n: usize| -> Vec<Column> {
        (0..n)
            .map(|i| Column::new(format!("c{i}"), Type::Boolean).not_null())
            .collect()
    };
    assert!(define("t", &flags(896)).is_ok());
    assert!(matches!(
        define("t", &flags(897)),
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
        assert_eq!(schema.ids, (1..=n as u16).collect::<Vec<_>>());
        assert_eq!(usize::from(schema.next_column), n + 1);
        assert_eq!(schema.next_index, 1);
        for (given, stored) in columns.iter().zip(&schema.columns) {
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
    let mut nullable = bytes.clone();
    nullable[12] = 2;
    assert_eq!(Schema::decode(&nullable), None);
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
