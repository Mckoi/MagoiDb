//! The encodings: each `FixedWidth` type at its lowest, highest and middle values, read
//! back, and stored so that byte order is value order.

use std::fmt::Debug;

use crate::collections::FixedWidth;
use crate::engine::RecordKey;
use crate::test_support::Rng;

fn encode<T: FixedWidth>(value: &T) -> Vec<u8> {
    let mut bytes = vec![0; T::WIDTH];
    value.encode(&mut bytes);
    bytes
}

/// Each value reads back as itself, and sorting by bytes sorts by value.
fn check<T: FixedWidth + Ord + Debug + Clone>(mut values: Vec<T>) {
    for v in &values {
        assert_eq!(&T::decode(&encode(v)), v);
    }
    let mut by_bytes = values.clone();
    by_bytes.sort_by_key(|v| encode(v));
    values.sort();
    assert_eq!(by_bytes, values);
}

macro_rules! check_ints {
    ($rng:expr, $($t:ty),*) => {$(
        let mut values: Vec<$t> = vec![<$t>::MIN, <$t>::MIN + 1, <$t>::MAX - 1, <$t>::MAX];
        values.push(<$t>::MIN / 2 + <$t>::MAX / 2);
        values.extend([0, 1].map(|v| v as $t));
        values.extend((0..50).map(|_| $rng.next() as $t));
        check(values);
        assert_eq!(<$t as FixedWidth>::WIDTH, size_of::<$t>());
    )*};
}

#[test]
fn every_fixed_width_type_reads_back_in_value_order() {
    let mut rng = Rng::new(3);
    check_ints!(rng, u8, u16, u32, u64, u128, i8, i16, i32, i64, i128);
    check_ints!(rng, i8, i16, i32, i64);
    for v in [-1i8, 0, 1] {
        check(vec![v]);
    }
    // Signed values are stored with the sign bit flipped.
    assert_eq!(encode(&i16::MIN), [0x00, 0x00]);
    assert_eq!(encode(&-1i16), [0x7F, 0xFF]);
    assert_eq!(encode(&0i16), [0x80, 0x00]);
    assert_eq!(encode(&1u32), [0, 0, 0, 1]);
    check(
        (0..50)
            .map(|_| rng.bytes(3).try_into().unwrap())
            .collect::<Vec<[u8; 3]>>(),
    );
    check(vec![[0u8; 3], [0xFF; 3], [0x80, 0, 0]]);
    let keys = [0, 1, u128::MAX, u128::MAX / 2, 1 << 64];
    check(keys.map(RecordKey::from_u128).to_vec());
    assert_eq!(encode(&RecordKey::from_u128(1)), encode(&1u128));
    let mut pairs: Vec<(u16, i8)> = vec![(0, i8::MIN), (0, i8::MAX), (u16::MAX, -1), (1, 0)];
    pairs.extend((0..50).map(|_| (rng.below(4) as u16, rng.next() as i8)));
    check(pairs);
    assert_eq!(<(u16, (i8, [u8; 5])) as FixedWidth>::WIDTH, 8);
}
