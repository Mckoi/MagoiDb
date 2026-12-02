//! The row codec: row ids, the escape, the varint and zigzag codecs, and row bodies of
//! every type, round trip and refused, whole and of chosen slots.

use super::support::{escapy_bytes, value};
use crate::model::tables::value::{
    Cell, decode_body, decode_body_of, decode_entry, decode_row_id, encode_body, encode_entry,
    encode_row_id, escape, escaped_len, raw, unescape,
};
use crate::model::tables::{Error, Type, Value};
use crate::test_support::Rng;

const TYPES: [Type; 5] = [
    Type::Integer,
    Type::Real,
    Type::Text,
    Type::Blob,
    Type::Boolean,
];

fn id_bytes(row: u64) -> Vec<u8> {
    let mut out = Vec::new();
    encode_row_id(row, &mut out);
    out
}

#[test]
fn row_ids_round_trip_in_numeric_order_without_high_bytes() {
    let mut rng = Rng::new(1);
    let mut rows: Vec<u64> = vec![0, 1, 127, 128, u64::MAX, u64::MAX - 1, 1 << 63];
    rows.extend((0..500).map(|_| rng.next() >> rng.below(64)));
    rows.sort_unstable();
    let mut last: Option<Vec<u8>> = None;
    for &row in &rows {
        let bytes = id_bytes(row);
        assert_eq!(bytes.len(), 10);
        assert!(bytes.iter().all(|&b| b < 0x80));
        assert_eq!(decode_row_id(&bytes), Some(row));
        if let Some(last) = &last {
            assert!(*last <= bytes, "byte order is numeric order");
        }
        last = Some(bytes);
    }
    // More than 64 bits, a high byte, too few bytes.
    let mut too_big = id_bytes(u64::MAX);
    too_big[0] = 2;
    assert_eq!(decode_row_id(&too_big), None);
    let mut high = id_bytes(5);
    high[9] = 0x85;
    assert_eq!(decode_row_id(&high), None);
    assert_eq!(decode_row_id(&id_bytes(5)[..9]), None);
}

#[test]
fn the_escape_round_trips_and_leaves_no_0xff() {
    let mut rng = Rng::new(2);
    for n in [0, 1, 2, 10, 300] {
        for _ in 0..50 {
            let bytes = escapy_bytes(&mut rng, n);
            let mut escaped = Vec::new();
            escape(&bytes, &mut escaped);
            assert!(!escaped.contains(&0xFF));
            assert_eq!(escaped.len(), escaped_len(&bytes));
            assert_eq!(unescape(&escaped).unwrap(), bytes);
        }
    }
    let mut escaped = Vec::new();
    escape(&[0xFE, 0xFF, 7], &mut escaped);
    assert_eq!(escaped, [0xFE, 0, 0xFE, 1, 7]);
    // A raw `0xFF`, a `0xFE` at the end or before anything but 0 or 1.
    assert_eq!(unescape(&[1, 0xFF]), None);
    assert_eq!(unescape(&[1, 0xFE]), None);
    assert_eq!(unescape(&[0xFE, 2]), None);
}

#[test]
fn varints_and_zigzag_round_trip() {
    let mut rng = Rng::new(3);
    let mut values = vec![0, 1, 0x7F, 0x80, u64::MAX, u64::MAX >> 1];
    values.extend((0..500).map(|_| rng.next() >> rng.below(64)));
    // Each length's edges: the first number of the length, and the last two groups of
    // its top byte, `0x7E` and `0x7F`, the only ones whose last byte needs the escape.
    for len in 1..=10u32 {
        let low = if len == 1 { 0 } else { 1u64 << (7 * (len - 1)) };
        values.push(low);
        if len < 10 {
            values.push((0x7E << (7 * (len - 1))) | (low.max(1) - 1));
            values.push((0x80u64 << (7 * (len - 1))) - 1);
        }
    }
    for n in values {
        let mut out = Vec::new();
        raw::put_varint(n, &mut out);
        assert!((1..=10).contains(&out.len()));
        let (last, rest) = out.split_last().unwrap();
        assert!(*last >= 0x80 && rest.iter().all(|&b| b < 0x80), "{n:#x}");
        // At most one byte more after the escape, and never past 10 bytes.
        let escaped = escaped_len(&out);
        assert!(escaped <= 10 && escaped - out.len() <= 1, "{n:#x}");
        assert_eq!(escaped > out.len(), *last >= 0xFE, "{n:#x}");
        out.push(42);
        let mut rest = &out[..];
        assert_eq!(raw::get_varint(&mut rest), Some(n));
        assert_eq!(rest, [42]);
    }
    for v in [0, -1, 1, i64::MIN, i64::MAX, -12345, 67890] {
        assert_eq!(raw::unzigzag(raw::zigzag(v)), v);
    }
    // Small magnitudes take one byte, whatever the sign, and the largest ten bytes,
    // with nothing to escape.
    assert_eq!(raw::zigzag(-1), 1);
    assert_eq!(raw::zigzag(1), 2);
    for v in [i64::MIN, i64::MAX] {
        let mut out = Vec::new();
        raw::put_varint(raw::zigzag(v), &mut out);
        assert_eq!((out.len(), escaped_len(&out)), (10, 10));
    }
    // A number that does not end within 10 bytes, or holds more than 64 bits, or is
    // cut short.
    assert_eq!(raw::get_varint(&mut &[0x00u8; 10][..]), None);
    let mut big = vec![0x7F; 9];
    big.push(0x82);
    assert_eq!(raw::get_varint(&mut &big[..]), None);
    assert_eq!(raw::get_varint(&mut &[0x00u8][..]), None);
}

#[test]
fn rows_of_every_type_round_trip() {
    let mut rng = Rng::new(4);
    for _ in 0..500 {
        let n = 1 + rng.below(20) as usize;
        let types: Vec<Type> = (0..n).map(|_| TYPES[rng.below(5) as usize]).collect();
        let ids: Vec<u16> = (0..n as u16).collect();
        let cells: Vec<Cell> = types
            .iter()
            .map(|&ty| {
                if ty.is_string() && rng.one_in(6) {
                    Cell::Large
                } else {
                    Cell::Value(value(&mut rng, ty, true))
                }
            })
            .collect();
        let version = rng.next() as u32;
        let body = encode_body(version, &cells, &types, &ids).unwrap();
        assert_eq!(
            decode_body(&body, &types, &[]),
            Some((version, cells.clone()))
        );
        let row = rng.next() >> rng.below(64);
        let entry = encode_entry(row, &body);
        assert!(!entry.contains(&0xFF));
        assert_eq!(decode_entry(&entry), Some((row, body)));
    }
}

#[test]
fn null_and_empty_differ_and_nan_round_trips() {
    let types = [Type::Text, Type::Blob, Type::Real];
    let ids = [1, 2, 3];
    let empty = [
        Cell::Value(Value::text("")),
        Cell::Value(Value::blob(vec![])),
        Cell::Value(Value::Real(f64::NAN)),
    ];
    let nulls = [
        Cell::Value(Value::Null),
        Cell::Value(Value::Null),
        Cell::Value(Value::Real(-0.0)),
    ];
    let a = encode_body(1, &empty, &types, &ids).unwrap();
    let b = encode_body(1, &nulls, &types, &ids).unwrap();
    assert_ne!(a, b);
    assert_eq!(decode_body(&a, &types, &[]).unwrap().1, empty);
    assert_eq!(decode_body(&b, &types, &[]).unwrap().1, nulls);
    assert_ne!(Value::Real(0.0), Value::Real(-0.0));
    assert_eq!(Value::Real(f64::NAN), Value::Real(f64::NAN));
}

#[test]
fn bodies_that_do_not_read_are_refused() {
    let types = [Type::Integer, Type::Boolean, Type::Text];
    let ids = [1, 2, 3];
    let cells = [
        Cell::Value(Value::Integer(300)),
        Cell::Value(Value::Boolean(true)),
        Cell::Value(Value::text("hi")),
    ];
    let body = encode_body(9, &cells, &types, &ids).unwrap();
    // Bytes left over, and every cut short.
    let mut long = body.clone();
    long.push(0);
    assert_eq!(decode_body(&long, &types, &[]), None);
    for cut in 0..body.len() {
        assert_eq!(decode_body(&body[..cut], &types, &[]), None, "cut at {cut}");
    }
    // A null bit past the last column; a BOOLEAN that is not 0 or 1; TEXT that is not
    // UTF-8.
    let mut stray = body.clone();
    stray[7] |= 0x80;
    assert_eq!(decode_body(&stray, &types, &[]), None);
    let mut boolean = body.clone();
    let at = body.len() - 4;
    assert_eq!(boolean[at], 1);
    boolean[at] = 2;
    assert_eq!(decode_body(&boolean, &types, &[]), None);
    let mut utf8 = body.clone();
    let last = utf8.len() - 1;
    utf8[last] = 0xC0;
    assert_eq!(decode_body(&utf8, &types, &[]), None);
    // A version of more than 32 bits, or with a byte of 0x80 or more.
    let mut big = body.clone();
    big[0] = 0x10;
    assert_eq!(decode_body(&big, &types, &[]), None);
    let mut high = body.clone();
    high[2] = 0x80;
    assert_eq!(decode_body(&high, &types, &[]), None);
    // A large mark in a column that cannot be large.
    assert_eq!(
        decode_body(&body, &[Type::Integer, Type::Boolean, Type::Integer], &[]),
        None
    );
}

#[test]
fn a_value_of_the_wrong_type_is_refused() {
    let types = [Type::Integer, Type::Text];
    let ids = [4, 9];
    let err = encode_body(
        1,
        &[
            Cell::Value(Value::Integer(1)),
            Cell::Value(Value::Integer(2)),
        ],
        &types,
        &ids,
    )
    .unwrap_err();
    assert!(matches!(
        err,
        Error::WrongValue {
            column: 9,
            expected: Type::Text
        }
    ));
    let err = encode_body(1, &[Cell::Large, Cell::Large], &types, &ids).unwrap_err();
    assert!(matches!(
        err,
        Error::WrongValue {
            column: 4,
            expected: Type::Integer
        }
    ));
    let err = encode_body(1, &[Cell::Large], &types, &ids).unwrap_err();
    assert!(matches!(
        err,
        Error::ColumnCount {
            given: 1,
            expected: 2
        }
    ));
}

/// A row written with fewer slots than its table now has reads, in each slot it lacks,
/// the fill value given, or NULL; its own slots read as written.
#[test]
fn a_row_with_fewer_slots_reads_the_fill_values() {
    let mut rng = Rng::new(11);
    for _ in 0..300 {
        let n = 1 + rng.below(20) as usize;
        let types: Vec<Type> = (0..n).map(|_| TYPES[rng.below(5) as usize]).collect();
        let ids: Vec<u16> = (1..=n as u16).collect();
        let written = rng.below(n as u64 + 1) as usize;
        let cells: Vec<Cell> = types[..written]
            .iter()
            .map(|&ty| Cell::Value(value(&mut rng, ty, true)))
            .collect();
        let fills: Vec<Option<Value>> = types
            .iter()
            .map(|&ty| (!rng.one_in(3)).then(|| value(&mut rng, ty, false)))
            .collect();
        let body = encode_body(7, &cells, &types[..written], &ids[..written]).unwrap();
        let (version, read) = decode_body(&body, &types, &fills).unwrap();
        assert_eq!(version, 7);
        assert_eq!(read[..written], cells[..]);
        for i in written..n {
            let expected = fills[i].clone().unwrap_or(Value::Null);
            assert_eq!(read[i], Cell::Value(expected), "slot {i}");
        }
        // With no fill values, NULL.
        let (_, bare) = decode_body(&body, &types, &[]).unwrap();
        assert!(
            bare[written..]
                .iter()
                .all(|c| *c == Cell::Value(Value::Null))
        );
        // A row with more slots than the table is malformed.
        if written > 0 {
            assert_eq!(decode_body(&body, &types[..written - 1], &[]), None);
        }
    }
}

/// The count of slots is two bytes, seven bits to a byte, so the escape never lengthens
/// it; a count with a byte of `0x80` or more does not read, nor one that names null
/// bits the body lacks.
#[test]
fn the_count_of_slots_round_trips_beside_escaped_bytes() {
    let mut rng = Rng::new(12);
    for n in [0usize, 1, 7, 8, 9, 126, 127, 128, 254, 255, 256, 4024] {
        let types = vec![Type::Blob; n];
        let ids: Vec<u16> = (1..=n as u16).collect();
        let cells: Vec<Cell> = (0..n)
            .map(|_| Cell::Value(Value::blob(escapy_bytes(&mut rng, 3))))
            .collect();
        let body = encode_body(0xFEFF, &cells, &types, &ids).unwrap();
        assert_eq!(usize::from(body[5]) << 7 | usize::from(body[6]), n);
        assert!(body[5] < 0x80 && body[6] < 0x80);
        assert_eq!(
            decode_body(&body, &types, &[]),
            Some((0xFEFF, cells.clone()))
        );
        let entry = encode_entry(9, &body);
        assert_eq!(decode_entry(&entry), Some((9, body.clone())));
        // The escaped count is the count's own bytes.
        assert_eq!(entry[10 + escaped_len(&body[..5])..][..2], body[5..7]);
    }
    let types = [Type::Integer; 3];
    let five = || Cell::Value(Value::Integer(5));
    let body = encode_body(1, &[five(), five(), five()], &types, &[1, 2, 3]).unwrap();
    let mut high = body.clone();
    high[6] |= 0x80;
    assert_eq!(decode_body(&high, &types, &[]), None);
    let mut more = body.clone();
    more[5] = 1;
    assert_eq!(decode_body(&more, &types, &[]), None);
}

/// A slot of every type, dropped from the table's live columns, is stepped over by the
/// codec as any other: the store reads every slot, and the handle hides the dropped.
#[test]
fn a_value_of_every_type_is_stepped_over_to_the_next_slot() {
    let mut rng = Rng::new(13);
    for &ty in &TYPES {
        for _ in 0..20 {
            let types = [ty, Type::Integer];
            let cells = [
                Cell::Value(value(&mut rng, ty, false)),
                Cell::Value(Value::Integer(rng.next() as i64)),
            ];
            let body = encode_body(3, &cells, &types, &[1, 2]).unwrap();
            assert_eq!(decode_body(&body, &types, &[]).unwrap().1, cells);
        }
    }
}

/// A body read of chosen slots (`docs/sql-new-reads-plan.md`, section 13) against the whole
/// body read: random rows of every type, large marks among them, written with fewer slots
/// than the table and read with fill values, and random choices (in any order, a slot twice,
/// none): the whole read's cells of the slots chosen; every cut short, a byte left over and a
/// random byte changed refused by the one exactly where by the other.
#[test]
fn a_body_of_chosen_slots_reads_as_the_whole_body_does() {
    let mut rng = Rng::new(0x5107);
    for round in 0..2_000 {
        let n = 1 + rng.below(12) as usize;
        let types: Vec<Type> = (0..n).map(|_| TYPES[rng.below(5) as usize]).collect();
        let ids: Vec<u16> = (1..=n as u16).collect();
        let written = match rng.one_in(3) {
            true => rng.below(n as u64 + 1) as usize,
            false => n,
        };
        let cells: Vec<Cell> = (types[..written].iter())
            .map(|&ty| match ty.is_string() && rng.one_in(6) {
                true => Cell::Large,
                false => Cell::Value(value(&mut rng, ty, true)),
            })
            .collect();
        let fills: Vec<Option<Value>> = (types.iter())
            .map(|&ty| (!rng.one_in(3)).then(|| value(&mut rng, ty, false)))
            .collect();
        let body = encode_body(round, &cells, &types[..written], &ids[..written]).unwrap();
        let chosen: Vec<usize> = (0..rng.below(n as u64 + 2))
            .map(|_| rng.below(n as u64) as usize)
            .collect();
        let whole = decode_body(&body, &types, &fills).unwrap();
        let of = decode_body_of(&body, &types, &fills, &chosen);
        let want: Vec<Cell> = chosen.iter().map(|&i| whole.1[i].clone()).collect();
        assert_eq!(of, Some((whole.0, want)), "round {round}");
        for cut in 0..body.len() {
            assert_eq!(
                decode_body_of(&body[..cut], &types, &fills, &chosen),
                None,
                "round {round}, cut at {cut}"
            );
        }
        let mut long = body.clone();
        long.push(0);
        assert_eq!(decode_body_of(&long, &types, &fills, &chosen), None);
        let mut changed = body.clone();
        let at = rng.below(body.len() as u64) as usize;
        changed[at] = rng.next() as u8;
        assert_eq!(
            decode_body_of(&changed, &types, &fills, &chosen).is_some(),
            decode_body(&changed, &types, &fills).is_some(),
            "round {round}, byte {at} changed"
        );
    }
    // A TEXT cell not chosen is still UTF-8.
    let types = [Type::Integer, Type::Text];
    let cells = [
        Cell::Value(Value::Integer(1)),
        Cell::Value(Value::text("hi")),
    ];
    let mut body = encode_body(1, &cells, &types, &[1, 2]).unwrap();
    let last = body.len() - 1;
    body[last] = 0xC0;
    assert_eq!(decode_body_of(&body, &types, &[], &[0]), None);
}
