//! The key layout: `[table u32][kind u8][part u24][low u64]`, every key of a table in
//! one range, and the system keys outside every table.

use crate::engine::RecordKey;
use crate::model::is_system_key;
use crate::model::tables::store::{Layout, Shape};
use crate::model::tables::{
    CATALOG, LOG, STAMP, TABLE_IDS, Type, chunk_key, index_key, kind, large_key, rows_keys,
    schema_key, sequence_key, table_keys,
};

#[test]
fn keys_are_laid_out_as_the_plan_says() {
    let t = 0x0102_0304u32;
    let top = u128::from(t) << 96;
    assert_eq!(schema_key(t), RecordKey::from_u128(top));
    assert_eq!(sequence_key(t).as_u128(), top | 1 << 88);
    assert_eq!(chunk_key(t, 71).as_u128(), top | 2 << 88 | 71);
    assert_eq!(rows_keys(t), chunk_key(t, 0)..=chunk_key(t, u64::MAX));
    assert_eq!(
        rows_keys(t).end().as_u128(),
        top | 2 << 88 | u128::from(u64::MAX)
    );
    assert_eq!(index_key(t, 0x0506).as_u128(), top | 3 << 88 | 0x0506 << 64);
    assert_eq!(
        large_key(t, 0xFFFF, u64::MAX).as_u128(),
        top | u128::from(kind::LARGE) << 88 | 0xFFFF << 64 | u128::from(u64::MAX)
    );
    assert_eq!(
        [
            kind::SCHEMA,
            kind::SEQUENCE,
            kind::ROWS,
            kind::INDEX,
            kind::LARGE
        ],
        [0, 1, 2, 3, 4]
    );
}

#[test]
fn a_tables_keys_are_one_range_and_system_keys_lie_outside_every_table() {
    for t in [1, 2, 0x7FFF_FFFF, u32::MAX - 1] {
        let range = table_keys(t);
        for key in [
            schema_key(t),
            sequence_key(t),
            chunk_key(t, 0),
            chunk_key(t, u64::MAX),
            index_key(t, u16::MAX),
            large_key(t, u16::MAX, u64::MAX),
        ] {
            assert!(range.contains(&key));
            assert!(!is_system_key(key));
        }
        assert!(!range.contains(&schema_key(t + 1)));
        assert!(!range.contains(&large_key(t - 1, u16::MAX, u64::MAX)));
        for key in [STAMP, LOG, CATALOG, TABLE_IDS] {
            assert!(!range.contains(&key));
            assert!(is_system_key(key));
        }
    }
    assert!(table_keys(u32::MAX).contains(&TABLE_IDS));
    assert_eq!(
        Shape::new(9, Layout::Rows, &[(1, Type::Integer)]).table(),
        9
    );
}
