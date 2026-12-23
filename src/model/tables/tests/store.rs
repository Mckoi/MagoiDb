//! The store: rows of every type with NULLs and bodies full of `0xFE` and `0xFF`,
//! against a model in memory, through a transaction and through a view of each head;
//! which values go large; the row cap; and what a refusal leaves.

use std::collections::BTreeMap;
use std::io::Read;

use super::support::{Sim, check_chunks, chunks, escapy_bytes, model_err, setup, text, value};
use crate::engine::{RecordKey, Snapshot, Store};
use crate::model::named;
use crate::model::tables::store::{DEFAULT_CHUNK_MAX, Layout, Shape, Stored, large_keys};
use crate::model::tables::value::{Cell, encode_body, encode_entry};
use crate::model::tables::{Error, INLINE_MAX, MAX_ROW, Type, Value, chunk_key, large_key};
use crate::test_support::Rng;

const TABLE: u32 = 1;

/// Every type, twice for the strings, with column ids that are not positions.
const COLUMNS: [(u16, Type); 7] = [
    (1, Type::Integer),
    (2, Type::Real),
    (3, Type::Text),
    (4, Type::Blob),
    (5, Type::Boolean),
    (7, Type::Text),
    (9, Type::Blob),
];

fn shape() -> Shape {
    Shape::new(TABLE, Layout::Rows, &COLUMNS)
}

/// The rows the model holds: each row's version and values.
type Rows = BTreeMap<u64, (u32, Vec<Value>)>;

/// Checks the table against the model: a scan, a `get` of every row and of rows that
/// are missing, every row's length and which of its values are large, and the large
/// values' records, which must be exactly those of the large cells. Returns how many
/// values are large.
fn check<S: Snapshot<Store = Store<Sim>>>(s: &S, model: &Rows) -> usize {
    let shape = shape();
    let ids: Vec<u16> = COLUMNS.iter().map(|&(id, _)| id).collect();
    let types: Vec<Type> = COLUMNS.iter().map(|&(_, ty)| ty).collect();
    let scanned: Vec<(u64, Stored)> = shape.scan(s, 0).unwrap().map(Result::unwrap).collect();
    assert_eq!(
        scanned.iter().map(|(row, _)| *row).collect::<Vec<_>>(),
        model.keys().copied().collect::<Vec<_>>()
    );
    let mut large = Vec::new();
    for (row, stored) in scanned {
        let (version, expected) = &model[&row];
        assert_eq!(stored.version, *version);
        assert_eq!(shape.get(s, row).unwrap().as_ref(), Some(&stored));
        let body = encode_body(stored.version, &stored.cells, &types, &ids).unwrap();
        assert!(encode_entry(row, &body).len() <= MAX_ROW);
        for (i, cell) in stored.cells.iter().enumerate() {
            let len = expected[i].string_bytes().map_or(0, <[u8]>::len);
            if cell.is_large() {
                large.push(large_key(TABLE, COLUMNS[i].0, row));
                assert!(len > 0, "an empty value is never large");
            } else {
                assert!(len <= INLINE_MAX, "a long value kept inline");
            }
        }
        assert_eq!(&shape.load_all(s, row, stored).unwrap(), expected);
        assert_eq!(shape.values(s, row).unwrap().as_ref(), Some(expected));
    }
    large.sort();
    assert_eq!(large_keys(s, TABLE), large);
    let count = large.len();
    check_chunks(s, TABLE, DEFAULT_CHUNK_MAX);
    // Missing rows: below, between and above.
    for row in [0, 2, 1000, u64::MAX] {
        if !model.contains_key(&row) {
            assert_eq!(shape.get(s, row).unwrap(), None);
            assert_eq!(shape.values(s, row).unwrap(), None);
        }
    }
    // A scan from the middle.
    if let Some(&mid) = model.keys().nth(model.len() / 2) {
        let from: Vec<u64> = shape.scan(s, mid).unwrap().map(|r| r.unwrap().0).collect();
        assert_eq!(
            from,
            model.range(mid..).map(|(row, _)| *row).collect::<Vec<_>>()
        );
    }
    count
}

/// Random puts and removes in transactions, checked after each call against the model
/// and after each commit through a view of the new head.
#[test]
fn random_rows_match_a_model() {
    let (_c, _magoi, db) = setup("tables_store_model");
    let shape = shape();
    let mut rng = Rng::new(11);
    let mut model = Rows::new();
    let (mut kept_large, mut large, mut removed_large) = (0, 0, 0);
    for _ in 0..12 {
        let mut tx = named::begin(&db).unwrap();
        for _ in 0..12 {
            let row = 1 + rng.below(30);
            let old = shape.get(&tx, row).unwrap();
            if rng.one_in(4) {
                let removed = shape.remove(&mut tx, row).unwrap();
                assert_eq!(removed.is_some(), model.remove(&row).is_some());
                if let Some((stored, touched)) = removed {
                    let large: Vec<u16> = (0..COLUMNS.len())
                        .filter(|&i| stored.cells[i].is_large())
                        .map(|i| COLUMNS[i].0)
                        .collect();
                    removed_large += large.len();
                    assert_eq!(touched, large);
                }
            } else {
                // A new value for most columns; now and then a large value kept, as an
                // update of other columns keeps it.
                let mut cells = Vec::new();
                let mut expected = Vec::new();
                for (i, &(_, ty)) in COLUMNS.iter().enumerate() {
                    let kept = old.as_ref().is_some_and(|old| old.cells[i].is_large());
                    if kept && rng.one_in(2) {
                        cells.push(Cell::Large);
                        kept_large += 1;
                        expected.push(model[&row].1[i].clone());
                    } else {
                        let v = value(&mut rng, ty, true);
                        cells.push(Cell::Value(v.clone()));
                        expected.push(v);
                    }
                }
                let version = old.as_ref().map_or(1, |old| old.version + 1);
                // Every string of this shape can go large, so no row is too long.
                shape
                    .put(&mut tx, row, version, &cells, old.as_ref())
                    .unwrap();
                model.insert(row, (version, expected));
            }
            large += check(&tx, &model);
        }
        let head = tx.commit().unwrap();
        check(&db.view_at(head.index).unwrap(), &model);
    }
    // The run reached what it is for.
    assert!(
        kept_large > 5 && large > 50 && removed_large > 5,
        "{kept_large} {large} {removed_large}"
    );
}

#[test]
fn which_values_go_large() {
    let (_c, _magoi, db) = setup("tables_store_large");
    let mut tx = named::begin(&db).unwrap();
    let texts = Shape::new(
        TABLE,
        Layout::Rows,
        &[
            (1, Type::Text),
            (2, Type::Text),
            (3, Type::Text),
            (4, Type::Blob),
        ],
    );
    let get = |tx: &named::Tx<Sim>, row| texts.get(tx, row).unwrap().unwrap().cells;
    let a = |n| Cell::Value(Value::text("a".repeat(n)));
    let blob = |bytes: Vec<u8>| Cell::Value(Value::blob(bytes));

    // 255 bytes stay inline, 256 go large; an empty value is never large.
    let cells = [a(INLINE_MAX), a(INLINE_MAX + 1), a(0), blob(vec![])];
    assert_eq!(texts.put(&mut tx, 1, 1, &cells, None).unwrap(), [2]);
    let stored = get(&tx, 1);
    assert_eq!(stored[0], a(INLINE_MAX));
    assert!(stored[1].is_large());
    assert_eq!(stored[2], a(0));
    assert_eq!(stored[3], blob(vec![]));

    // Four values of 249 bytes fit: 10 + 5 + 2 + 1 + 4 * 251 = 1,022. With three of
    // them a byte longer the row does not, and the first of the longest goes large.
    let cells = [a(249), a(249), a(249), blob(vec![b'b'; 249])];
    assert_eq!(texts.put(&mut tx, 2, 1, &cells, None).unwrap(), []);
    let cells = [a(249), a(250), a(250), blob(vec![b'b'; 250])];
    assert_eq!(texts.put(&mut tx, 3, 1, &cells, None).unwrap(), [2]);
    let stored = get(&tx, 3);
    assert!(stored[1].is_large() && !stored[0].is_large() && !stored[2].is_large());

    // The longest by its escaped length: a blob of 200 bytes of 0xFF is 400 escaped,
    // longer than the texts of 250.
    let cells = [a(250), a(250), a(250), blob(vec![0xFF; 200])];
    assert_eq!(texts.put(&mut tx, 4, 1, &cells, None).unwrap(), [4]);
    assert!(get(&tx, 4)[3].is_large());

    // A value of 0xFE and 0xFF that fits stays inline.
    let escapy = blob(escapy_bytes(&mut Rng::new(5), 255));
    let cells = [a(10), a(10), a(10), escapy.clone()];
    assert_eq!(texts.put(&mut tx, 5, 1, &cells, None).unwrap(), []);
    assert_eq!(get(&tx, 5)[3], escapy);

    // Text of many-byte characters counts its bytes: 300 characters are more than 255
    // bytes.
    let wide = Cell::Value(Value::text(text(&mut Rng::new(6), 300)));
    assert_eq!(
        texts
            .put(&mut tx, 6, 1, &[wide, a(1), a(1), blob(vec![1])], None)
            .unwrap(),
        [1]
    );
    tx.commit().unwrap();
}

#[test]
fn a_row_too_long_with_every_value_large_is_refused_and_changes_nothing() {
    let (_c, _magoi, db) = setup("tables_store_too_long");
    let mut tx = named::begin(&db).unwrap();
    // 120 INTEGER columns of 10 bytes each, and one TEXT column.
    let mut columns: Vec<(u16, Type)> = (0..120).map(|id| (id, Type::Integer)).collect();
    columns.push((120, Type::Text));
    let wide = Shape::new(TABLE, Layout::Rows, &columns);
    let mut cells: Vec<Cell> = (0..120)
        .map(|_| Cell::Value(Value::Integer(i64::MIN)))
        .collect();
    cells.push(Cell::Value(Value::text("x".repeat(100))));
    // The row id, the version, the count, 16 bytes of null bits, the integers and the
    // large mark. `i64::MIN` is ten bytes, none of which needs the escape, the version
    // five and the count two.
    let err = model_err(wide.put(&mut tx, 1, 1, &cells, None));
    assert!(
        matches!(err, Error::RowTooLong { len, limit: MAX_ROW } if len == 10 + 5 + 2 + 16 + 120 * 10 + 1),
        "{err:?}"
    );
    assert_eq!(chunks(&tx, TABLE), []);
    assert_eq!(large_keys(&tx, TABLE), Vec::<RecordKey>::new());
    // Small integers fit.
    let small: Vec<Cell> = (0..121)
        .map(|i| {
            Cell::Value(if i < 120 {
                Value::Integer(1)
            } else {
                Value::Null
            })
        })
        .collect();
    wide.put(&mut tx, 1, 1, &small, None).unwrap();
}

#[test]
fn wrong_values_are_refused_before_any_edit() {
    let (_c, _magoi, db) = setup("tables_store_wrong");
    let mut tx = named::begin(&db).unwrap();
    let shape = shape();
    let mut cells: Vec<Cell> = COLUMNS.iter().map(|_| Cell::Value(Value::Null)).collect();
    cells[3] = Cell::Value(Value::blob(vec![1; 1000]));
    cells[5] = Cell::Value(Value::blob(vec![1; 1000]));
    let err = model_err(shape.put(&mut tx, 1, 1, &cells, None));
    assert!(matches!(
        err,
        Error::WrongValue {
            column: 7,
            expected: Type::Text
        }
    ));
    let err = model_err(shape.put(&mut tx, 1, 1, &cells[..3], None));
    assert!(matches!(
        err,
        Error::ColumnCount {
            given: 3,
            expected: 7
        }
    ));
    assert_eq!(chunks(&tx, TABLE), []);
    assert_eq!(large_keys(&tx, TABLE), Vec::<RecordKey>::new());
}

#[test]
fn large_values_kept_replaced_and_removed() {
    let (_c, _magoi, db) = setup("tables_store_kept");
    let mut tx = named::begin(&db).unwrap();
    let pair = Shape::new(TABLE, Layout::Rows, &[(3, Type::Integer), (8, Type::Text)]);
    let key = large_key(TABLE, 8, 1);
    let long = "L".repeat(600);
    let cells = [
        Cell::Value(Value::Integer(1)),
        Cell::Value(Value::text(&long)),
    ];
    assert_eq!(pair.put(&mut tx, 1, 1, &cells, None).unwrap(), [8]);
    assert_eq!(tx.get(key).unwrap(), long.as_bytes());

    // Kept while another column changes: the record is not touched.
    let old = pair.get(&tx, 1).unwrap().unwrap();
    let cells = [Cell::Value(Value::Integer(2)), Cell::Large];
    assert_eq!(pair.put(&mut tx, 1, 2, &cells, Some(&old)).unwrap(), []);
    assert_eq!(
        pair.values(&tx, 1).unwrap().unwrap(),
        [Value::Integer(2), Value::text(&long)]
    );
    let mut bytes = Vec::new();
    pair.large(&tx, 1, 8)
        .unwrap()
        .read_to_end(&mut bytes)
        .unwrap();
    assert_eq!(bytes, long.as_bytes());

    // Replaced by another large value, then by a short one: the record goes.
    let old = pair.get(&tx, 1).unwrap().unwrap();
    let other = "M".repeat(700);
    let cells = [
        Cell::Value(Value::Integer(2)),
        Cell::Value(Value::text(&other)),
    ];
    assert_eq!(pair.put(&mut tx, 1, 3, &cells, Some(&old)).unwrap(), [8]);
    assert_eq!(tx.get(key).unwrap(), other.as_bytes());
    let old = pair.get(&tx, 1).unwrap().unwrap();
    let cells = [
        Cell::Value(Value::Integer(2)),
        Cell::Value(Value::text("short")),
    ];
    assert_eq!(pair.put(&mut tx, 1, 4, &cells, Some(&old)).unwrap(), [8]);
    assert_eq!(tx.len(key).unwrap(), 0);
    assert_eq!(pair.get(&tx, 1).unwrap().unwrap().version, 4);

    // Removing a row removes its large values; the last row leaves no chunk.
    let cells = [Cell::Value(Value::Null), Cell::Value(Value::text(&long))];
    pair.put(&mut tx, 2, 1, &cells, None).unwrap();
    let (stored, touched) = pair.remove(&mut tx, 2).unwrap().unwrap();
    assert_eq!(touched, [8]);
    assert!(stored.cells[1].is_large());
    assert_eq!(large_keys(&tx, TABLE), Vec::<RecordKey>::new());
    assert!(pair.remove(&mut tx, 2).unwrap().is_none());
    let (stored, touched) = pair.remove(&mut tx, 1).unwrap().unwrap();
    assert_eq!((stored.version, touched), (4, vec![]));
    assert_eq!(stored.cells[1], Cell::Value(Value::text("short")));
    assert_eq!(chunks(&tx, TABLE), []);
    let head = tx.commit().unwrap();
    assert_eq!(chunks(&db.view_at(head.index).unwrap(), TABLE), []);
}

#[test]
fn a_chunk_that_does_not_read_is_malformed() {
    let (_c, _magoi, db) = setup("tables_store_malformed");
    let mut tx = named::begin(&db).unwrap();
    let shape = shape();
    // An entry shorter than a row id, then one whose body is not a row, then one with no
    // end: each an error at the key of the chunk it is in, and of no other.
    let (first, last) = (chunk_key(TABLE, 5), chunk_key(TABLE, u64::MAX));
    let cells: Vec<Cell> = COLUMNS.iter().map(|_| Cell::Value(Value::Null)).collect();
    shape.put(&mut tx, 9, 1, &cells, None).unwrap();
    let at = |err: Error, chunk: RecordKey| match err {
        Error::Malformed { key, .. } => assert_eq!(key, chunk),
        err => panic!("{err:?}"),
    };
    tx.put(first, &[1, 2, 0xFF]).unwrap();
    at(model_err(shape.get(&tx, 1)), first);
    assert!(shape.get(&tx, 9).unwrap().is_some());
    tx.put(first, &encode_entry(1, &[0, 0, 0, 1])).unwrap();
    at(model_err(shape.get(&tx, 1)), first);
    at(model_err(shape.put(&mut tx, 2, 1, &cells, None)), first);
    let whole = tx.get(last).unwrap();
    tx.put(first, &[]).unwrap();
    tx.put(last, &whole[..whole.len() - 1]).unwrap();
    at(model_err(shape.get(&tx, 9)), last);
    assert!(matches!(shape.scan(&tx, 0), Err(err) if Error::of(&err).is_some()));
    let mut entry = encode_entry(1, &[0, 0, 0, 1]);
    entry.push(0xFF);
    tx.put(last, &entry).unwrap();
    assert!(matches!(
        model_err(shape.get(&tx, 1)),
        Error::Malformed { .. }
    ));
    let mut rows = shape.scan(&tx, 0).unwrap();
    assert!(rows.next().unwrap().is_err());
    assert!(rows.next().is_none());
    drop(rows);
    // A large mark whose record is missing.
    let one = Shape::new(TABLE, Layout::Rows, &[(3, Type::Text)]);
    let body = encode_body(1, &[Cell::Large], &[Type::Text], &[3]).unwrap();
    let mut entry = encode_entry(1, &body);
    entry.push(0xFF);
    tx.put(last, &entry).unwrap();
    assert!(matches!(
        model_err(one.values(&tx, 1)),
        Error::Malformed { .. }
    ));
}

/// A row exactly at the cap fits at every version: a version takes five bytes, none of
/// which the escape lengthens.
#[test]
fn a_row_at_the_cap_fits_at_every_version() {
    let (_c, _magoi, db) = setup("tables_store_versions");
    let mut tx = named::begin(&db).unwrap();
    // 10 + 5 + 2 + 112 null bytes + 893 one-byte values + one two-byte value = 1,024.
    let columns: Vec<(u16, Type)> = (1..=894).map(|id| (id, Type::Integer)).collect();
    let wide = Shape::new(TABLE, Layout::Rows, &columns);
    let mut cells: Vec<Cell> = (0..894).map(|_| Cell::Value(Value::Integer(1))).collect();
    cells[0] = Cell::Value(Value::Integer(100));
    let types: Vec<Type> = columns.iter().map(|&(_, ty)| ty).collect();
    let ids: Vec<u16> = columns.iter().map(|&(id, _)| id).collect();
    let body = encode_body(1, &cells, &types, &ids).unwrap();
    assert_eq!(encode_entry(1, &body).len(), MAX_ROW);
    for version in [1, 253, 254, 255, 0xFEFF, 0xFFFF_FFFE, u32::MAX] {
        wide.put(&mut tx, 1, version, &cells, None).unwrap();
        assert_eq!(wide.get(&tx, 1).unwrap().unwrap().version, version);
    }
}
