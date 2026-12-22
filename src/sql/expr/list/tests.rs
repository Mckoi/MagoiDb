//! An `IN`'s list searched (`docs/sql-in-list-plan.md`, section 4): which sets a list has,
//! what drops them, and that a search gives what the elements taken in turn give, over the
//! edges of each type and over random lists. The statements are in `sql/tests/in_list.rs`.

use super::*;
use crate::sql::expr::ArithmeticOp;
use crate::sql::expr::eval::{Env, eval};
use crate::test_support::Rng;

const SPAN: Span = Span { start: 0, end: 1 };

fn int(i: i64) -> Value {
    Value::Integer(i)
}

fn real(r: f64) -> Value {
    Value::Real(r)
}

/// Two values of one type, TEXT by `collation`.
fn index(collation: Option<&str>) -> By {
    By::Index(collation.map(str::to_string))
}

/// How the binder compares `x` with `element`, TEXT by `collation`.
fn by(x: &Value, element: &Value, collation: &str) -> By {
    match (x, element) {
        (Value::Integer(_), Value::Real(_)) | (Value::Real(_), Value::Integer(_)) => By::Numbers,
        (Value::Text(_), _) => index(Some(collation)),
        _ => index(None),
    }
}

/// The list of `values` that `x` is compared with.
fn list_for(x: &Value, values: &[Value]) -> Box<List> {
    let elements = values.iter().map(|v| {
        let by = by(x, v, "binary");
        (Bound::Const(v.clone()), by)
    });
    List::of(elements.collect())
}

/// `x [NOT] IN (list)`, evaluated with lists searched from `from` elements.
fn value(x: &Value, list: &List, negated: bool, from: usize) -> Value {
    let collations = Collations::new();
    let bound = Bound::In {
        operand: Box::new(Bound::Const(x.clone())),
        list: Box::new(list.clone()),
        negated,
        span: SPAN,
    };
    let env = Env::plain(&collations);
    searching_from(from, || eval(&bound, &[], &env).unwrap().into_owned())
}

/// Asserts that `x IN` and `NOT IN` the list give, searched, what they give in turn, and
/// gives the value of `x IN`. A NULL `x` and an empty list are answered before the search.
#[track_caller]
fn both_ways(x: &Value, list: &List) -> Value {
    let mut given = Vec::new();
    for negated in [false, true] {
        let searches = VALUES_SEARCHED.get();
        let in_turn = value(x, list, negated, usize::MAX);
        assert_eq!(VALUES_SEARCHED.get(), searches, "in turn");
        let searched = value(x, list, negated, 1);
        let ran = u64::from(!x.is_null() && !list.is_empty());
        assert_eq!(VALUES_SEARCHED.get(), searches + ran, "{x:?}, {list:?}");
        assert_eq!(searched, in_turn, "{x:?}, negated {negated}, {list:?}");
        given.push(in_turn);
    }
    let negation = match &given[0] {
        Value::Boolean(b) => Value::Boolean(!b),
        _ => Value::Null,
    };
    assert_eq!(given[1], negation, "{x:?}, {list:?}");
    given.remove(0)
}

/// The sets of `list`: each its `By` and its values.
fn sets(list: &List) -> Option<Vec<(By, Vec<Value>)>> {
    let collations = Collations::new();
    list.searched(&collations).map(|searched| {
        (searched.sets.iter())
            .map(|(by, set)| (by.clone(), set.values().to_vec()))
            .collect()
    })
}

#[test]
fn a_set_for_each_way_of_comparing() {
    // One type: sorted, each once, a NULL left out of the values.
    let list = list_for(&int(0), &[int(5), int(3), int(5), Value::Null, int(-1)]);
    assert_eq!(
        sets(&list),
        Some(vec![(index(None), vec![int(-1), int(3), int(5)])])
    );
    // INTEGERs with REALs, either way round.
    let mixed = [int(2), real(2.5), int(1), real(0.5)];
    let (ints, reals) = (vec![int(1), int(2)], vec![real(0.5), real(2.5)]);
    assert_eq!(
        sets(&list_for(&int(0), &mixed)),
        Some(vec![
            (index(None), ints.clone()),
            (By::Numbers, reals.clone())
        ])
    );
    assert_eq!(
        sets(&list_for(&real(0.0), &mixed)),
        Some(vec![(By::Numbers, ints), (index(None), reals)])
    );
    // Two collations, `A` and `a` one value under `nocase`.
    let of = |t: &str, c: &str| (Bound::Const(Value::text(t)), index(Some(c)));
    let list = List::of(vec![
        of("b", "nocase"),
        of("B", "binary"),
        of("A", "nocase"),
        of("a", "nocase"),
        of("a", "binary"),
    ]);
    assert_eq!(
        sets(&list),
        Some(vec![
            (
                index(Some("nocase")),
                vec![Value::text("A"), Value::text("b")]
            ),
            (
                index(Some("binary")),
                vec![Value::text("B"), Value::text("a")]
            ),
        ])
    );
    for (x, held) in [("B", true), ("b", true), ("A", true), ("a", true)] {
        assert_eq!(both_ways(&Value::text(x), &list), Value::Boolean(held));
    }
    assert_eq!(both_ways(&Value::text("c"), &list), Value::Boolean(false));
    // NULLs alone.
    let list = list_for(&int(0), &[Value::Null, Value::Null]);
    assert_eq!(sets(&list), Some(vec![(index(None), vec![])]));
    assert_eq!(both_ways(&int(1), &list), Value::Null);
}

/// A NULL written among the values of the first set does not hide a value of a later one.
#[test]
fn a_null_in_one_set_and_the_value_in_another() {
    let values = [Value::Null, int(1), real(1.5), int(2)];
    let list = list_for(&real(0.0), &values);
    assert_eq!(both_ways(&real(1.0), &list), Value::Boolean(true));
    assert_eq!(both_ways(&real(1.5), &list), Value::Boolean(true));
    assert_eq!(both_ways(&real(3.0), &list), Value::Null);
    let list = list_for(&int(0), &values);
    assert_eq!(both_ways(&int(2), &list), Value::Boolean(true));
    assert_eq!(both_ways(&int(3), &list), Value::Null);
}

/// A list that holds anything but constants is taken in turn, and so is one of two types
/// compared one way.
#[test]
fn what_has_no_sets() {
    let one_over_zero = Bound::Arithmetic {
        op: ArithmeticOp::Divide,
        left: Box::new(Bound::Const(int(1))),
        right: Box::new(Bound::Const(int(0))),
        span: SPAN,
    };
    for other in [
        Bound::Column(0),
        Bound::Outer(0),
        one_over_zero,
        Bound::Const(Value::Boolean(true)),
    ] {
        let mut elements: Vec<(Bound, By)> = (0..5)
            .map(|i| (Bound::Const(int(i)), index(None)))
            .collect();
        elements.insert(3, (other.clone(), index(None)));
        assert_eq!(sets(&List::of(elements)), None, "{other:?}");
    }
}

#[test]
fn a_change_drops_the_sets_and_a_clone_has_none() {
    let mut list = list_for(&int(0), &[int(4), int(3), int(2), int(1)]);
    let shown = format!("{list:?}");
    let sorted = |list: &List| list.searched.get().is_some();
    assert!(!sorted(&list));
    let before = LISTS_SORTED.get();
    for _ in 0..3 {
        assert!(sets(&list).is_some());
    }
    assert_eq!(LISTS_SORTED.get(), before + 1);
    // What is sorted shows nowhere: not in the text, nor in what it is equal to.
    assert_eq!(format!("{list:?}"), shown);
    assert_eq!(shown, format!("{:?}", list.to_vec()));
    let clone = list.clone();
    assert!(sorted(&list) && !sorted(&clone));
    assert_eq!(clone, list);
    // Through the walk the planner changes an expression by.
    let mut bound = Bound::In {
        operand: Box::new(Bound::Column(0)),
        list: list.clone(),
        negated: false,
        span: SPAN,
    };
    let collations = Collations::new();
    let env = Env::plain(&collations);
    let holds = |bound: &Bound, x: i64| eval(bound, &[int(x)], &env).unwrap().into_owned();
    assert_eq!(holds(&bound, 4), Value::Boolean(true));
    let mut stack = Vec::new();
    assert!(bound.parts_mut(&mut stack).is_none());
    for part in stack {
        if *part == Bound::Const(int(4)) {
            *part = Bound::Const(int(9));
        }
    }
    assert_eq!(holds(&bound, 4), Value::Boolean(false));
    assert_eq!(holds(&bound, 9), Value::Boolean(true));
    list.iter_mut().next().unwrap().0 = Bound::Const(int(7));
    assert!(!sorted(&list));
    assert_ne!(clone, list);
}

/// The values at the edges of each type's order, each looked for in the list of them all,
/// in the list of all the others, and in each list of one.
#[test]
fn the_edges() {
    let two_53 = 9_007_199_254_740_992;
    let numbers = vec![
        real(0.0),
        real(-0.0),
        real(f64::NAN),
        real(-f64::NAN),
        real(f64::INFINITY),
        real(f64::NEG_INFINITY),
        real(5e-324),
        real(-5e-324),
        real(1.0),
        real(two_53 as f64),
        real(two_53 as f64 + 2.0),
        real(9_223_372_036_854_775_808.0),
        real(-9_223_372_036_854_775_808.0),
        int(0),
        int(1),
        int(-1),
        int(two_53 - 1),
        int(two_53),
        int(two_53 + 1),
        int(two_53 + 2),
        int(i64::MAX),
        int(i64::MAX - 1),
        int(i64::MIN),
        int(i64::MIN + 1),
    ];
    let texts = ["", "a", "A", "b", "B", "ab", "AB", "é", "É", "\u{10ffff}"];
    let blobs = [&b""[..], b"\0", b"\0\0", b"a", b"A", b"\xff"];
    let kinds = [
        numbers,
        texts.map(Value::text).to_vec(),
        blobs.map(Value::blob).to_vec(),
        vec![Value::Boolean(false), Value::Boolean(true)],
    ];
    let mut found = 0;
    for values in &kinds {
        for (i, x) in values.iter().enumerate() {
            assert_eq!(
                both_ways(x, &list_for(x, values)),
                Value::Boolean(true),
                "{x:?}"
            );
            let mut others = values.clone();
            others.remove(i);
            for v in &others {
                both_ways(x, &list_for(x, std::slice::from_ref(v)));
            }
            let among = both_ways(x, &list_for(x, &others));
            found += u32::from(among == Value::Boolean(true));
        }
    }
    // Those equal to another: 0 and 0.0, 1 and 1.0, 2^53 and 2^53 + 2 and their REALs, and
    // the least INTEGER and its REAL.
    assert_eq!(found, 10);
    // Equal under `nocase` alone.
    let of = |c: &str| {
        let elements = texts.map(|t| (Bound::Const(Value::text(t)), index(Some(c))));
        List::of(elements.to_vec())
    };
    assert_eq!(
        both_ways(&Value::text("aB"), &of("nocase")),
        Value::Boolean(true)
    );
    assert_eq!(
        both_ways(&Value::text("aB"), &of("binary")),
        Value::Boolean(false)
    );
}

/// Random lists of 0 to 40 constants of each type, NULLs and both collations among them.
#[test]
fn a_search_gives_what_the_elements_give_in_turn() {
    let mut rng = Rng::new(0x494e_4c53);
    let (mut yes, mut no, mut null) = (0, 0, 0);
    for _ in 0..4_000 {
        let kind = rng.below(5);
        let draw = |rng: &mut Rng| {
            let near = rng.below(30) as i64 - 15;
            match kind {
                0 | 1 if rng.one_in(3) => real(near as f64 / 2.0),
                0 | 1 => int(near),
                2 => {
                    let letters = ["a", "A", "b", "B", ""];
                    let mut text = String::new();
                    for _ in 0..rng.below(4) {
                        text.push_str(letters[rng.below(5) as usize]);
                    }
                    Value::text(text)
                }
                3 => Value::blob(vec![near as u8; rng.below(3) as usize]),
                _ => Value::Boolean(rng.one_in(2)),
            }
        };
        let x = draw(&mut rng);
        let nulls = [0, 5, 40][rng.below(3) as usize];
        let n = rng.below(41);
        let elements = (0..n).map(|_| {
            let v = match nulls > 0 && rng.one_in(nulls) {
                true => Value::Null,
                false => draw(&mut rng),
            };
            let collation = ["binary", "nocase"][rng.below(2) as usize];
            let by = by(&x, &v, collation);
            (Bound::Const(v), by)
        });
        let list = List::of(elements.collect());
        // The list's `By`s hold for any operand of `x`'s type.
        for _ in 0..8 {
            let other = draw(&mut rng);
            let same = std::mem::discriminant(&other) == std::mem::discriminant(&x);
            let x = if same { &other } else { &x };
            match both_ways(x, &list) {
                Value::Boolean(true) => yes += 1,
                Value::Boolean(false) => no += 1,
                _ => null += 1,
            }
        }
        assert_eq!(both_ways(&Value::Null, &list).is_null(), n > 0);
    }
    eprintln!("lists: {yes} in, {no} not in, {null} NULL");
    assert!(yes > 3_000 && no > 3_000 && null > 1_000);
}
