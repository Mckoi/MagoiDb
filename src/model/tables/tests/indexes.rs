//! Indexes: the prefix rule for random values of every type under both collations;
//! every type with both forms of slot, after random inserts, updates and deletes,
//! single and in batches, against a sorted model, with each read; NULLs and the lowest INTEGER, whose
//! prefixes are equal; uniqueness; what a definition refuses; and an index whose
//! prefix decides reading no row.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::ops::Bound;

use super::support::{Sim, model_err, reference_cmp, setup_tables, transact};
use crate::magoi::RecordKey;
use crate::model::tables::index::{compare_value, prefix};
use crate::model::tables::schema::Schema;
use crate::model::tables::{
    Collations, Column, Db, Error, Index, Table, TableDef, Type, Value, index_key, large_key,
    rows_key, sequence_key,
};
use crate::test_support::Rng;

/// Values of `ty` that collide, tie and sit at the edges, NULL among them.
fn pick(rng: &mut Rng, ty: Type) -> Value {
    if rng.one_in(6) {
        return Value::Null;
    }
    match ty {
        Type::Integer => Value::Integer(match rng.below(8) {
            0 => i64::MIN,
            1 => i64::MAX,
            2 => -1,
            3 => 0,
            _ => rng.below(12) as i64 - 4,
        }),
        Type::Real => Value::Real(match rng.below(8) {
            0 => f64::NAN,
            1 => -f64::NAN,
            2 => -0.0,
            3 => 0.0,
            4 => f64::NEG_INFINITY,
            5 => f64::from_bits(u64::MAX),
            _ => rng.below(6) as f64 - 2.5,
        }),
        Type::Boolean => Value::Boolean(rng.one_in(2)),
        Type::Text => {
            let words = [
                "",
                "a",
                "A",
                "ab",
                "AB",
                "aB\u{0}",
                "abcdefgh",
                "ABCDEFGHi",
                "abcdefghj",
                "U0000000001",
                "U0000000002",
                "u0000000002",
                "é",
                "É",
            ];
            if rng.one_in(10) {
                // Large: read from its record at every comparison.
                Value::text(format!("{}{}", "Q".repeat(300), rng.below(3)))
            } else {
                Value::text(words[rng.below(words.len() as u64) as usize])
            }
        }
        Type::Blob => {
            let blobs: [&[u8]; 8] = [
                b"",
                b"\0",
                b"\0\0",
                &[0xFF; 3],
                &[0xFE, 0xFF],
                b"abcdefgh",
                b"abcdefgh\0",
                b"abcdefghz",
            ];
            if rng.one_in(10) {
                Value::blob(vec![0xFF; 300 + rng.below(2) as usize])
            } else {
                Value::blob(blobs[rng.below(blobs.len() as u64) as usize])
            }
        }
    }
}

#[test]
fn a_prefix_never_orders_two_values_against_the_index_order() {
    let collations = Collations::new();
    let mut rng = Rng::new(41);
    for (ty, collation) in [
        (Type::Integer, None),
        (Type::Real, None),
        (Type::Boolean, None),
        (Type::Blob, None),
        (Type::Text, Some("binary")),
        (Type::Text, Some("nocase")),
    ] {
        let order = collation.map(|c| collations.get(c).unwrap().as_ref());
        let text = collation.map(|c| collations.prefix(c).unwrap());
        let mut values: Vec<Value> = (0..300).map(|_| pick(&mut rng, ty)).collect();
        // And values of every bit, for the numbers.
        values.extend((0..200).map(|_| match ty {
            Type::Integer => Value::Integer(rng.next() as i64),
            Type::Real => Value::Real(f64::from_bits(rng.next())),
            _ => pick(&mut rng, ty),
        }));
        for a in &values {
            for b in &values {
                let (pa, pb) = (prefix(a, text), prefix(b, text));
                let ord = compare_value(order, a, b);
                // The index's comparator against the reference order.
                assert_eq!(
                    ord,
                    reference_cmp(collation == Some("nocase"), a, b),
                    "{a:?} {b:?}"
                );
                if pa < pb {
                    assert_eq!(ord, Ordering::Less, "{a:?} {b:?} under {collation:?}");
                }
                // For the numbers, equal prefixes that are not all zeros are equal
                // values.
                if pa == pb && pa != [0; 8] && !ty.is_string() {
                    assert_eq!(ord, Ordering::Equal, "{a:?} {b:?}");
                }
            }
        }
    }
    // NULL and the lowest INTEGER share the prefix of all zeros, and NULL is first.
    assert_eq!(prefix(&Value::Null, None), [0; 8]);
    assert_eq!(prefix(&Value::Integer(i64::MIN), None), [0; 8]);
    assert_eq!(
        compare_value(None, &Value::Null, &Value::Integer(i64::MIN)),
        Ordering::Less
    );
    // A BOOLEAN's prefix is never all zeros.
    assert_ne!(prefix(&Value::Boolean(false), None), [0; 8]);
}

/// `Collations::compare`, the public order the SQL layer compares by, is the
/// reference order over random values of each type and both collations; `None` for
/// two types, and for TEXT under a collation the set lacks.
#[test]
fn the_public_comparison_is_the_index_order() {
    let collations = Collations::new();
    let mut rng = Rng::new(42);
    let types = [
        Type::Integer,
        Type::Real,
        Type::Boolean,
        Type::Blob,
        Type::Text,
    ];
    for ty in types {
        let mut values: Vec<Value> = (0..200).map(|_| pick(&mut rng, ty)).collect();
        values.extend((0..100).map(|_| match ty {
            Type::Integer => Value::Integer(rng.next() as i64),
            Type::Real => Value::Real(f64::from_bits(rng.next())),
            _ => pick(&mut rng, ty),
        }));
        let names: &[Option<&str>] = match ty {
            Type::Text => &[None, Some("binary"), Some("nocase")],
            // A name given for values that are not TEXT is not looked up.
            _ => &[None, Some("binary"), Some("missing")],
        };
        for &name in names {
            for a in &values {
                for b in &values {
                    let want = reference_cmp(name == Some("nocase"), a, b);
                    assert_eq!(collations.compare(name, a, b), Some(want), "{a:?} {b:?}");
                }
            }
        }
    }
    // Two values of two types, NULL aside, have no order.
    let one = [
        Value::Integer(1),
        Value::Real(1.0),
        Value::Boolean(true),
        Value::text("1"),
        Value::blob(*b"1"),
    ];
    for (i, a) in one.iter().enumerate() {
        for (j, b) in one.iter().enumerate() {
            let got = collations.compare(Some("binary"), a, b);
            assert_eq!(got.is_some(), i == j, "{a:?} {b:?}");
        }
        assert_eq!(
            collations.compare(None, &Value::Null, a),
            Some(Ordering::Less)
        );
        assert_eq!(
            collations.compare(None, a, &Value::Null),
            Some(Ordering::Greater)
        );
    }
    let null = Value::Null;
    assert_eq!(
        collations.compare(None, &null, &null),
        Some(Ordering::Equal)
    );
    // TEXT under a collation the set lacks, NULL beside it included.
    let (a, b) = (Value::text("a"), Value::text("B"));
    assert_eq!(collations.compare(Some("missing"), &a, &b), None);
    let without = Collations::new().without("nocase");
    assert_eq!(without.compare(Some("nocase"), &a, &b), None);
    assert_eq!(
        collations.compare(Some("nocase"), &a, &b),
        Some(Ordering::Less)
    );
    assert_eq!(collations.compare(None, &a, &b), Some(Ordering::Greater));
}

fn columns() -> Vec<Column> {
    vec![
        Column::new("i", Type::Integer),
        Column::new("r", Type::Real),
        Column::new("b", Type::Boolean),
        Column::new("t", Type::Text),
        Column::new("n", Type::Text).collate("nocase"),
        Column::new("x", Type::Blob),
        Column::new("u", Type::Integer),
    ]
}

/// Every type with both forms of slot, an index of two columns, and a unique one.
fn indexes() -> Vec<Index> {
    vec![
        Index::new("i", &["i"]),
        Index::new("i_np", &["i"]).without_prefix(),
        Index::new("r", &["r"]),
        Index::new("r_np", &["r"]).without_prefix(),
        Index::new("b", &["b"]),
        Index::new("b_np", &["b"]).without_prefix(),
        Index::new("t", &["t"]),
        Index::new("t_p", &["t"]).with_prefix(),
        Index::new("n", &["n"]),
        Index::new("n_p", &["n"]).with_prefix(),
        Index::new("x", &["x"]),
        Index::new("x_p", &["x"]).with_prefix(),
        Index::new("n_i", &["n", "i"]).with_prefix(),
        Index::new("i_n", &["i", "n"]),
        Index::new("u", &["u"]).unique(),
    ]
}

type Rows = BTreeMap<u64, Vec<Value>>;

/// The row ids of `index` in its order, from the model.
fn expected(table: &Table, index: &Index, rows: &Rows) -> Vec<u64> {
    let cols: Vec<(usize, Option<&str>)> = index
        .columns()
        .iter()
        .map(|name| {
            let i = table
                .columns()
                .iter()
                .position(|c| c.name() == name)
                .unwrap();
            (i, table.columns()[i].collation())
        })
        .collect();
    let mut ids: Vec<u64> = rows.keys().copied().collect();
    ids.sort_by(|a, b| {
        for &(i, collation) in &cols {
            let ord = reference_cmp(collation == Some("nocase"), &rows[a][i], &rows[b][i]);
            if ord != Ordering::Equal {
                return ord;
            }
        }
        a.cmp(b)
    });
    ids
}

/// How the first `key.len()` columns of row `id` compare with `key` in the index.
fn key_cmp(table: &Table, index: &Index, row: &[Value], key: &[Value]) -> Ordering {
    for (name, k) in index.columns().iter().zip(key) {
        let i = table
            .columns()
            .iter()
            .position(|c| c.name() == name)
            .unwrap();
        let nocase = table.columns()[i].collation() == Some("nocase");
        let ord = reference_cmp(nocase, &row[i], k);
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

fn ids(iter: Result<crate::model::tables::IndexRows<'_>, crate::magoi::Error>) -> Vec<u64> {
    iter.unwrap().map(Result::unwrap).collect()
}

/// Every read of every index against the model: the whole order, the length, a
/// position, and a range from random bounds, forwards and backwards.
fn check(reads: &impl Reads, table: &Table, rows: &Rows, rng: &mut Rng) {
    for index in table.indexes() {
        let order = expected(table, index, rows);
        let name = index.name();
        assert_eq!(reads.from(table, name, &[]), order, "index {name}");
        assert_eq!(reads.len(table, name), order.len() as u64);
        let at = rng.below(order.len() as u64 + 1);
        assert_eq!(reads.at(table, name, at), order.get(at as usize).copied());
        // A key of one or all of the index's columns, from a row or at random.
        let row = random_row(rng);
        let mut key: Vec<Value> = index
            .columns()
            .iter()
            .map(|n| {
                let i = table.columns().iter().position(|c| c.name() == n).unwrap();
                match rows.values().nth(rng.below(rows.len() as u64 + 1) as usize) {
                    Some(r) if rng.one_in(2) => r[i].clone(),
                    _ => row[i].clone(),
                }
            })
            .collect();
        key.truncate(1 + rng.below(key.len() as u64) as usize);
        let mut other = key.clone();
        other[0] = row[table
            .columns()
            .iter()
            .position(|c| c.name() == index.columns()[0])
            .unwrap()]
        .clone();
        let as_bound = |v: &Vec<Value>, rng: &mut Rng| match rng.below(3) {
            0 => Bound::Included(v.clone()),
            1 => Bound::Excluded(v.clone()),
            _ => Bound::Unbounded,
        };
        let from = as_bound(&key, rng);
        let to = as_bound(&other, rng);
        let expected: Vec<u64> = order
            .iter()
            .copied()
            .filter(|id| {
                let ok_from = match &from {
                    Bound::Included(k) => key_cmp(table, index, &rows[id], k) != Ordering::Less,
                    Bound::Excluded(k) => key_cmp(table, index, &rows[id], k) == Ordering::Greater,
                    Bound::Unbounded => true,
                };
                let ok_to = match &to {
                    Bound::Included(k) => key_cmp(table, index, &rows[id], k) != Ordering::Greater,
                    Bound::Excluded(k) => key_cmp(table, index, &rows[id], k) == Ordering::Less,
                    Bound::Unbounded => true,
                };
                ok_from && ok_to
            })
            .collect();
        assert_eq!(
            reads.range(
                table,
                name,
                from.as_ref().map(Vec::as_slice),
                to.as_ref().map(Vec::as_slice)
            ),
            expected,
            "index {name} from {from:?} to {to:?}"
        );
        let mut reversed = expected;
        reversed.reverse();
        assert_eq!(
            reads.range_rev(
                table,
                name,
                from.as_ref().map(Vec::as_slice),
                to.as_ref().map(Vec::as_slice)
            ),
            reversed,
            "index {name} backwards from {from:?} to {to:?}"
        );
        assert_eq!(
            reads.count(
                table,
                name,
                from.as_ref().map(Vec::as_slice),
                to.as_ref().map(Vec::as_slice)
            ),
            reversed.len() as u64,
            "index {name} counted from {from:?} to {to:?}"
        );
        // The bounds crossed: nothing between them.
        if let (Bound::Included(_) | Bound::Excluded(_), Bound::Included(_) | Bound::Excluded(_)) =
            (&from, &to)
        {
            let crossed = reads.count(
                table,
                name,
                to.as_ref().map(Vec::as_slice),
                from.as_ref().map(Vec::as_slice),
            );
            let between = reads
                .range(
                    table,
                    name,
                    to.as_ref().map(Vec::as_slice),
                    from.as_ref().map(Vec::as_slice),
                )
                .len() as u64;
            assert_eq!(
                crossed, between,
                "index {name} counted from {to:?} to {from:?}"
            );
        }
        // An empty key is equal to every row.
        let empty: &[Value] = &[];
        assert_eq!(
            reads.count(table, name, Bound::Included(empty), Bound::Included(empty)),
            order.len() as u64
        );
        assert_eq!(
            reads.count(table, name, Bound::Excluded(empty), Bound::Unbounded),
            0
        );
        let from_key: Vec<u64> = order
            .iter()
            .copied()
            .filter(|id| key_cmp(table, index, &rows[id], &key) != Ordering::Less)
            .collect();
        assert_eq!(
            reads.from(table, name, &key),
            from_key,
            "index {name} from {key:?}"
        );
    }
}

/// The index reads of a transaction and of a view, alike.
trait Reads {
    fn from(&self, table: &Table, index: &str, key: &[Value]) -> Vec<u64>;
    fn range(
        &self,
        table: &Table,
        index: &str,
        from: Bound<&[Value]>,
        to: Bound<&[Value]>,
    ) -> Vec<u64>;
    fn range_rev(
        &self,
        table: &Table,
        index: &str,
        from: Bound<&[Value]>,
        to: Bound<&[Value]>,
    ) -> Vec<u64>;
    fn count(&self, table: &Table, index: &str, from: Bound<&[Value]>, to: Bound<&[Value]>) -> u64;
    fn len(&self, table: &Table, index: &str) -> u64;
    fn at(&self, table: &Table, index: &str, position: u64) -> Option<u64>;
}

impl Reads for crate::model::tables::Tx<Sim> {
    fn from(&self, table: &Table, index: &str, key: &[Value]) -> Vec<u64> {
        ids(self.index_from(table, index, key))
    }
    fn range(&self, t: &Table, i: &str, from: Bound<&[Value]>, to: Bound<&[Value]>) -> Vec<u64> {
        ids(self.index_range(t, i, from, to))
    }
    fn range_rev(
        &self,
        t: &Table,
        i: &str,
        from: Bound<&[Value]>,
        to: Bound<&[Value]>,
    ) -> Vec<u64> {
        ids(self.index_range_rev(t, i, from, to))
    }
    fn count(&self, t: &Table, i: &str, from: Bound<&[Value]>, to: Bound<&[Value]>) -> u64 {
        self.index_count(t, i, from, to).unwrap()
    }
    fn len(&self, table: &Table, index: &str) -> u64 {
        self.index_len(table, index).unwrap()
    }
    fn at(&self, table: &Table, index: &str, position: u64) -> Option<u64> {
        self.index_at(table, index, position).unwrap()
    }
}

impl Reads for crate::model::tables::View<Sim> {
    fn from(&self, table: &Table, index: &str, key: &[Value]) -> Vec<u64> {
        ids(self.index_from(table, index, key))
    }
    fn range(&self, t: &Table, i: &str, from: Bound<&[Value]>, to: Bound<&[Value]>) -> Vec<u64> {
        ids(self.index_range(t, i, from, to))
    }
    fn range_rev(
        &self,
        t: &Table,
        i: &str,
        from: Bound<&[Value]>,
        to: Bound<&[Value]>,
    ) -> Vec<u64> {
        ids(self.index_range_rev(t, i, from, to))
    }
    fn count(&self, t: &Table, i: &str, from: Bound<&[Value]>, to: Bound<&[Value]>) -> u64 {
        self.index_count(t, i, from, to).unwrap()
    }
    fn len(&self, table: &Table, index: &str) -> u64 {
        self.index_len(table, index).unwrap()
    }
    fn at(&self, table: &Table, index: &str, position: u64) -> Option<u64> {
        self.index_at(table, index, position).unwrap()
    }
}

/// A random row. The unique column `u` takes one of 100 values or NULL, so that a key
/// the index holds comes up now and then, and the table still grows.
fn random_row(rng: &mut Rng) -> Vec<Value> {
    let mut row: Vec<Value> = columns().iter().map(|c| pick(rng, c.ty())).collect();
    row[6] = if rng.one_in(4) {
        Value::Null
    } else {
        Value::Integer(rng.below(100) as i64)
    };
    row
}

/// The row other than `except` that holds `row`'s value in the unique column `u`.
fn holder(rows: &Rows, value: &Value, except: Option<u64>) -> Option<u64> {
    if value.is_null() {
        return None;
    }
    rows.iter()
        .find(|(id, r)| Some(**id) != except && &r[6] == value)
        .map(|(id, _)| *id)
}

/// The first two of `keys` that are one value, not NULL, as positions: the first whose
/// value an earlier one has, and the earliest of those.
fn twice(keys: &[(usize, Value)]) -> Option<(usize, usize)> {
    for (j, (pj, b)) in keys.iter().enumerate() {
        if let Some((pi, _)) = keys[..j].iter().find(|(_, a)| !a.is_null() && a == b) {
            return Some((*pi, *pj));
        }
    }
    None
}

/// One random batch call: `insert_rows`, `update_rows` or `delete_rows` of up to four
/// rows, applied to `rows` if the model says it runs, and otherwise refused as the model
/// says (a key of `u` held by a row that keeps it, or taken twice), changing nothing.
/// Returns how many were refused.
fn batch_call(
    tx: &mut crate::model::tables::Tx<Sim>,
    table: &Table,
    rows: &mut Rows,
    rng: &mut Rng,
) -> Result<u32, crate::magoi::Error> {
    let mut ids: Vec<u64> = rows.keys().copied().collect();
    for i in (1..ids.len()).rev() {
        ids.swap(i, rng.below(i as u64 + 1) as usize);
    }
    ids.truncate(1 + rng.below(4) as usize);
    let expect = |moved: &[(usize, u64, Value)], rows: &Rows| -> Option<Error> {
        let leaving: Vec<u64> = moved.iter().map(|m| m.1).collect();
        for (_, _, value) in moved {
            if let Some(h) = holder(rows, value, None)
                && !leaving.contains(&h)
            {
                return Some(Error::Duplicate {
                    index: "u".into(),
                    row: h,
                });
            }
        }
        let keys: Vec<(usize, Value)> = moved.iter().map(|m| (m.0, m.2.clone())).collect();
        twice(&keys).map(|(first, second)| Error::DuplicateRows {
            index: "u".into(),
            first,
            second,
        })
    };
    let outcome = match rng.below(3) {
        0 => {
            let mut new: Vec<Vec<Value>> = (0..1 + rng.below(4)).map(|_| random_row(rng)).collect();
            // Now and then two rows of the batch take one key of `u`, which no row of
            // the table holds.
            if new.len() > 1 && rng.one_in(2) {
                let u = Value::Integer(100 + rng.below(4) as i64);
                new[0][6] = u.clone();
                let last = new.len() - 1;
                new[last][6] = u;
            }
            let moved: Vec<(usize, u64, Value)> = new
                .iter()
                .enumerate()
                .map(|(i, r)| (i, 0, r[6].clone()))
                .collect();
            match expect(&moved, rows) {
                Some(err) => Err((err, model_err(tx.insert_rows(table, &new)))),
                None => {
                    let got = tx.insert_rows(table, &new)?;
                    rows.extend(got.into_iter().zip(new));
                    Ok(())
                }
            }
        }
        1 => {
            let names = ["i", "r", "b", "t", "n", "x", "u"];
            let columns: Vec<usize> = (0..names.len()).filter(|_| rng.one_in(3)).collect();
            let mut batch: Vec<(u64, Vec<Value>)> = ids
                .iter()
                .map(|&id| {
                    let new = random_row(rng);
                    (id, columns.iter().map(|&c| new[c].clone()).collect())
                })
                .collect();
            // Now and then the first and last rows take one key of `u`.
            if let Some(at) = columns.iter().position(|&c| c == 6)
                && batch.len() > 1
                && rng.one_in(2)
            {
                let u = Value::Integer(100 + rng.below(4) as i64);
                batch[0].1[at] = u.clone();
                let last = batch.len() - 1;
                batch[last].1[at] = u;
            }
            let mut after = rows.clone();
            for (id, values) in &batch {
                let row = after.get_mut(id).unwrap();
                for (&c, v) in columns.iter().zip(values) {
                    row[c] = v.clone();
                }
            }
            let moved: Vec<(usize, u64, Value)> = batch
                .iter()
                .enumerate()
                .filter(|(_, (id, _))| after[id][6] != rows[id][6])
                .map(|(i, (id, _))| (i, *id, after[id][6].clone()))
                .collect();
            let names: Vec<&str> = columns.iter().map(|&c| names[c]).collect();
            match expect(&moved, rows) {
                Some(err) => Err((err, model_err(tx.update_rows(table, &names, &batch)))),
                None => {
                    tx.update_rows(table, &names, &batch)?;
                    *rows = after;
                    Ok(())
                }
            }
        }
        _ => {
            tx.delete_rows(table, &ids)?;
            for id in &ids {
                rows.remove(id);
            }
            Ok(())
        }
    };
    match outcome {
        Ok(()) => Ok(0),
        Err((expected, got)) => {
            assert_eq!(format!("{got:?}"), format!("{expected:?}"));
            Ok(1)
        }
    }
}

/// Random inserts, updates and deletes on a table of every index form, single and in
/// batches, checked against a sorted model after random calls and through a view of
/// each head. A key the unique index holds for another row, or that two rows of a batch
/// take, is refused, as the model says, and the transaction goes on.
#[test]
fn every_form_of_index_keeps_its_order_against_a_model() {
    index_model("tables_indexes_model", false);
}

/// The same with the cache of probed rows: a row it held stale would put an index out
/// of order, or answer a read wrongly.
#[test]
fn every_form_of_index_keeps_its_order_with_the_cache_of_probed_rows() {
    index_model("tables_indexes_model_cached", true);
}

fn index_model(name: &str, cache: bool) {
    let (_c, _magoi, db) = setup_tables(name);
    let db = db.with_probe_cache(cache);
    let mut hits = 0;
    let cols = columns();
    let idx = indexes();
    let mut tx = db.begin().unwrap();
    let table = tx
        .create_table(&TableDef {
            name: "t",
            columns: &cols,
            indexes: &idx,
        })
        .unwrap();
    tx.commit().unwrap();
    // The slots' forms as decided.
    let forms: Vec<(&str, bool)> = table
        .indexes()
        .map(|i| (i.name(), i.has_prefix().unwrap()))
        .collect();
    assert_eq!(
        forms,
        [
            ("i", true),
            ("i_np", false),
            ("r", true),
            ("r_np", false),
            ("b", true),
            ("b_np", false),
            ("t", false),
            ("t_p", true),
            ("n", false),
            ("n_p", true),
            ("x", false),
            ("x_p", true),
            ("n_i", true),
            ("i_n", true),
            ("u", true),
        ]
    );
    let mut rng = Rng::new(43);
    let mut model = Rows::new();
    let (mut refused, mut batch_refused) = (0, 0);
    for _ in 0..16 {
        db.reserve_ids(&table, 10).unwrap();
        let seed = rng.next();
        let (changed, head) = transact(&db, |tx| {
            let mut rng = Rng::new(seed);
            let mut rows = model.clone();
            for _ in 0..10 {
                if rng.one_in(4) {
                    let n = batch_call(tx, &table, &mut rows, &mut rng)?;
                    refused += n;
                    batch_refused += n;
                    if rng.one_in(3) {
                        check(&*tx, &table, &rows, &mut rng);
                    }
                    continue;
                }
                let pick_row = rows.keys().nth(rng.below(rows.len() as u64) as usize).copied();
                match (rng.below(6), pick_row) {
                    (0..=2, _) | (_, None) => {
                        let row = random_row(&mut rng);
                        match holder(&rows, &row[6], None) {
                            Some(other) => {
                                let err = model_err(tx.insert(&table, &row));
                                assert!(
                                    matches!(&err, Error::Duplicate { index, row } if index == "u" && *row == other),
                                    "{err:?}"
                                );
                                refused += 1;
                            }
                            None => {
                                let id = tx.insert(&table, &row)?;
                                rows.insert(id, row);
                            }
                        }
                    }
                    (3, Some(id)) => {
                        assert!(tx.delete(&table, id)?);
                        rows.remove(&id);
                    }
                    (_, Some(id)) => {
                        let new = random_row(&mut rng);
                        let names = ["i", "r", "b", "t", "n", "x", "u"];
                        let mut changes = Vec::new();
                        let mut after = rows[&id].clone();
                        for (i, name) in names.iter().enumerate() {
                            if rng.one_in(3) {
                                changes.push((*name, new[i].clone()));
                                after[i] = new[i].clone();
                            }
                        }
                        match holder(&rows, &after[6], Some(id)) {
                            Some(other) => {
                                let err = model_err(tx.update(&table, id, &changes));
                                assert!(
                                    matches!(&err, Error::Duplicate { row, .. } if *row == other),
                                    "{err:?}"
                                );
                                refused += 1;
                            }
                            None => {
                                tx.update(&table, id, &changes)?;
                                rows.insert(id, after);
                            }
                        }
                    }
                }
                if rng.one_in(3) {
                    check(&*tx, &table, &rows, &mut rng);
                }
            }
            hits += tx.probes().map_or(0, |p| p.hits());
            Ok(rows)
        })
        .unwrap();
        model = changed;
        check(&db.view_at(head.index).unwrap(), &table, &model, &mut rng);
    }
    assert_eq!(hits > 0, cache, "{hits} probes answered by the cache");
    assert!(
        model.len() > 20 && refused > batch_refused && batch_refused > 0,
        "{} rows, {refused} refused, {batch_refused} of them batches",
        model.len()
    );
}

#[test]
fn nulls_sort_first_and_many_may_share_a_unique_index() {
    let (_c, _magoi, db) = setup_tables("tables_indexes_nulls");
    let mut tx = db.begin().unwrap();
    let t = tx
        .create_table(&TableDef {
            name: "t",
            columns: &[Column::new("v", Type::Integer)],
            indexes: &[Index::new("v", &["v"]).unique()],
        })
        .unwrap();
    let min = tx.insert(&t, &[Value::Integer(i64::MIN)]).unwrap();
    let a = tx.insert(&t, &[Value::Null]).unwrap();
    let one = tx.insert(&t, &[Value::Integer(1)]).unwrap();
    let b = tx.insert(&t, &[Value::Null]).unwrap();
    assert_eq!(ids(tx.index_from(&t, "v", &[])), [a, b, min, one]);
    assert_eq!(
        ids(tx.index_from(&t, "v", &[Value::Integer(i64::MIN)])),
        [min, one]
    );
    assert_eq!(
        ids(tx.index_range(&t, "v", Bound::Unbounded, Bound::Included(&[Value::Null]))),
        [a, b]
    );
    assert!(matches!(
        model_err(tx.insert(&t, &[Value::Integer(i64::MIN)])),
        Error::Duplicate { row, .. } if row == min
    ));
    // A count of the NULLs, of what follows them, and of a range that crosses.
    let null: &[Value] = &[Value::Null];
    let one_key: &[Value] = &[Value::Integer(1)];
    let count = |from, to| tx.index_count(&t, "v", from, to).unwrap();
    assert_eq!(count(Bound::Included(null), Bound::Included(null)), 2);
    assert_eq!(count(Bound::Excluded(null), Bound::Unbounded), 2);
    assert_eq!(count(Bound::Unbounded, Bound::Excluded(one_key)), 3);
    assert_eq!(count(Bound::Included(one_key), Bound::Included(null)), 0);
    tx.commit().unwrap();
}

/// A count refuses what a range refuses, on a transaction and on a view.
#[test]
fn a_count_is_refused_as_a_range_is() {
    let (_c, _magoi, db) = setup_tables("tables_indexes_count_refused");
    let mut tx = db.begin().unwrap();
    let t = tx
        .create_table(&TableDef {
            name: "t",
            columns: &[Column::new("k", Type::Text).not_null()],
            indexes: &[Index::primary("pk", &["k"])],
        })
        .unwrap();
    tx.insert(&t, &[Value::text("a")]).unwrap();
    let wrong: &[Value] = &[Value::Integer(1)];
    let long: &[Value] = &[Value::text("a"), Value::Null];
    let head = tx.commit().unwrap();
    let view = db.view_at(head.index).unwrap();
    let tx = db.begin().unwrap();
    for (from, to) in [
        (Bound::Included(wrong), Bound::Unbounded),
        (Bound::Unbounded, Bound::Excluded(long)),
    ] {
        assert_eq!(
            format!("{:?}", model_err(tx.index_count(&t, "pk", from, to))),
            format!("{:?}", model_err(tx.index_range(&t, "pk", from, to)))
        );
        assert_eq!(
            format!("{:?}", model_err(view.index_count(&t, "pk", from, to))),
            format!("{:?}", model_err(view.index_range(&t, "pk", from, to)))
        );
    }
    assert!(matches!(
        model_err(tx.index_count(&t, "nope", Bound::Unbounded, Bound::Unbounded)),
        Error::NoIndex(name) if name == "nope"
    ));
    assert!(matches!(
        model_err(view.index_count(&t, "nope", Bound::Unbounded, Bound::Unbounded)),
        Error::NoIndex(name) if name == "nope"
    ));
    assert_eq!(
        view.index_count(&t, "pk", Bound::Unbounded, Bound::Unbounded)
            .unwrap(),
        1
    );
}

#[test]
fn unique_keys_are_checked_at_each_call() {
    let (_c, _magoi, db) = setup_tables("tables_indexes_unique");
    let mut tx = db.begin().unwrap();
    let t = tx
        .create_table(&TableDef {
            name: "t",
            columns: &[
                Column::new("k", Type::Text).not_null().collate("nocase"),
                Column::new("v", Type::Integer),
            ],
            indexes: &[Index::primary("pk", &["k"])],
        })
        .unwrap();
    let ann = tx
        .insert(&t, &[Value::text("Ann"), Value::Integer(1)])
        .unwrap();
    let bob = tx
        .insert(&t, &[Value::text("Bob"), Value::Integer(2)])
        .unwrap();
    // The collation's equal is the index's: "ANN" is "Ann".
    assert!(matches!(
        model_err(tx.insert(&t, &[Value::text("ANN"), Value::Null])),
        Error::Duplicate { index, row } if index == "pk" && row == ann
    ));
    assert!(matches!(
        model_err(tx.update(&t, bob, &[("k", Value::text("ann"))])),
        Error::Duplicate { row, .. } if row == ann
    ));
    // A row may keep its own key, or change it to one equal under the collation.
    tx.update(
        &t,
        ann,
        &[("k", Value::text("ANN")), ("v", Value::Integer(3))],
    )
    .unwrap();
    // A swap, in an order that never breaks the key part way.
    tx.update(&t, ann, &[("k", Value::text("tmp"))]).unwrap();
    tx.update(&t, bob, &[("k", Value::text("ann"))]).unwrap();
    tx.update(&t, ann, &[("k", Value::text("bob"))]).unwrap();
    // A key deleted is free again.
    assert!(tx.delete(&t, bob).unwrap());
    let carl = tx.insert(&t, &[Value::text("Ann"), Value::Null]).unwrap();
    assert_eq!(ids(tx.index_from(&t, "pk", &[])), [carl, ann]);
    let head = tx.commit().unwrap();
    let view = db.view_at(head.index).unwrap();
    assert_eq!(ids(view.index_from(&t, "pk", &[Value::text("B")])), [ann]);
    assert!(matches!(
        model_err(view.index_from(&t, "nope", &[])),
        Error::NoIndex(name) if name == "nope"
    ));
    assert!(matches!(
        model_err(view.index_from(&t, "pk", &[Value::text("a"), Value::Null])),
        Error::ColumnCount {
            given: 2,
            expected: 1
        }
    ));
    assert!(matches!(
        model_err(view.index_from(&t, "pk", &[Value::Integer(1)])),
        Error::WrongValue {
            column: 1,
            expected: Type::Text
        }
    ));
}

#[test]
fn what_an_index_definition_refuses() {
    let collations = Collations::new().with("plain", |a: &str, b: &str| a.cmp(b));
    let cols = [
        Column::new("a", Type::Integer).not_null(),
        Column::new("b", Type::Text),
        Column::new("c", Type::Text).collate("plain"),
    ];
    let define = |indexes: &[Index]| {
        Schema::define(
            &TableDef {
                name: "t",
                columns: &cols,
                indexes,
            },
            &collations,
        )
    };
    assert!(define(&[Index::primary("pk", &["a"]), Index::new("b", &["b", "a"])]).is_ok());
    assert!(
        matches!(define(&[Index::new("x", &["z"])]), Err(Error::NoColumn(name)) if name == "z")
    );
    assert!(matches!(
        define(&[Index::new("x", &[])]),
        Err(Error::BadDefinition(_))
    ));
    assert!(matches!(
        define(&[Index::new("", &["a"])]),
        Err(Error::BadDefinition(_))
    ));
    assert!(matches!(
        define(&[Index::new("x", &["a", "a"])]),
        Err(Error::BadDefinition(_))
    ));
    assert!(matches!(
        define(&[Index::new("x", &["a"]), Index::new("x", &["b"])]),
        Err(Error::BadDefinition(_))
    ));
    assert!(matches!(
        define(&[Index::primary("pk", &["b"])]),
        Err(Error::BadDefinition(_))
    ));
    assert!(matches!(
        define(&[Index::primary("p1", &["a"]), Index::primary("p2", &["a"])]),
        Err(Error::BadDefinition(_))
    ));
    // A collation with no prefix function cannot give a prefix.
    assert!(matches!(
        define(&[Index::new("c", &["c"]).with_prefix()]),
        Err(Error::BadDefinition(_))
    ));
    assert!(define(&[Index::new("c", &["c"])]).is_ok());
    // A schema with indexes reads back as written.
    let schema = define(&[
        Index::primary("pk", &["a"]),
        Index::new("b", &["b", "a"]).with_prefix(),
        Index::new("c", &["c", "b"]).unique(),
        Index::new("a", &["a"]).without_prefix(),
    ])
    .unwrap();
    assert_eq!(schema.next_index, 5);
    assert_eq!(
        schema.indexes.iter().map(|i| i.id).collect::<Vec<_>>(),
        [1, 2, 3, 4]
    );
    assert!(schema.indexes[0].def.is_unique());
    let bytes = schema.encode();
    assert_eq!(Schema::decode(&bytes), Some(schema.clone()));
    let mut flags = bytes.clone();
    // [id 2][flags][name length]["a"][column count][column id 2]
    let at = bytes.len() - 6;
    assert_eq!(flags[at], 0, "the last index's flags");
    flags[at] = 8;
    assert_eq!(Schema::decode(&flags), None);
}

/// In an index of one INTEGER column with distinct values, the prefixes decide every
/// comparison, so a search reads no row: it works with the rows record replaced by bytes
/// that do not read. Without the prefix, the search fails on them.
#[test]
fn a_prefix_that_decides_reads_no_row() {
    let (_c, _magoi, db) = setup_tables("tables_indexes_no_read");
    let mut tx = db.begin().unwrap();
    let t = tx
        .create_table(&TableDef {
            name: "t",
            columns: &[
                Column::new("v", Type::Integer),
                Column::new("f", Type::Boolean),
            ],
            indexes: &[
                Index::new("v", &["v"]),
                Index::new("v_np", &["v"]).without_prefix(),
                Index::new("f", &["f"]),
            ],
        })
        .unwrap();
    for v in 0..20 {
        tx.insert(&t, &[Value::Integer(v * 3), Value::Boolean(v % 3 == 0)])
            .unwrap();
    }
    let flags = ids(tx.index_from(&t, "f", &[Value::Boolean(true)]));
    tx.raw().put(rows_key(t.id()), &[1, 2, 0xFF]).unwrap();
    assert_eq!(
        ids(tx.index_from(&t, "v", &[Value::Integer(30)])),
        (11..=20).collect::<Vec<_>>()
    );
    // Equal values of a BOOLEAN: the row ids decide, with no read.
    assert_eq!(ids(tx.index_from(&t, "f", &[Value::Boolean(true)])), flags);
    assert!(tx.index_from(&t, "v_np", &[Value::Integer(30)]).is_err());
    // An empty key starts at the first row of either form, reading none.
    assert_eq!(
        ids(tx.index_from(&t, "v_np", &[])),
        (1..=20).collect::<Vec<_>>()
    );
    assert_eq!(
        ids(tx.index_from(&t, "v", &[])),
        (1..=20).collect::<Vec<_>>()
    );
}

/// A unique index of two columns: the prefix of the first never decides, so the holder
/// of a key is found by reading rows for the second.
#[test]
fn a_unique_index_of_two_columns() {
    let (_c, _magoi, db) = setup_tables("tables_indexes_unique_two");
    let mut tx = db.begin().unwrap();
    let t = tx
        .create_table(&TableDef {
            name: "t",
            columns: &[
                Column::new("a", Type::Integer),
                Column::new("b", Type::Text),
            ],
            indexes: &[Index::new("ab", &["a", "b"]).unique()],
        })
        .unwrap();
    let r1 = tx
        .insert(&t, &[Value::Integer(1), Value::text("x")])
        .unwrap();
    let r2 = tx
        .insert(&t, &[Value::Integer(1), Value::text("y")])
        .unwrap();
    let r3 = tx
        .insert(&t, &[Value::Integer(2), Value::text("x")])
        .unwrap();
    assert!(matches!(
        model_err(tx.insert(&t, &[Value::Integer(1), Value::text("y")])),
        Error::Duplicate { row, .. } if row == r2
    ));
    assert!(matches!(
        model_err(tx.update(&t, r3, &[("a", Value::Integer(1))])),
        Error::Duplicate { row, .. } if row == r1
    ));
    // A NULL in the second column is equal to no other key.
    let n1 = tx.insert(&t, &[Value::Integer(1), Value::Null]).unwrap();
    let n2 = tx.insert(&t, &[Value::Integer(1), Value::Null]).unwrap();
    assert_eq!(ids(tx.index_from(&t, "ab", &[])), [n1, n2, r1, r2, r3]);
    assert_eq!(
        ids(tx.index_from(&t, "ab", &[Value::Integer(1), Value::text("y")])),
        [r2, r3]
    );
    assert_eq!(
        ids(tx.index_range(
            &t,
            "ab",
            Bound::Included(&[Value::Integer(1)]),
            Bound::Included(&[Value::Integer(1)])
        )),
        [n1, n2, r1, r2]
    );
    tx.commit().unwrap();
}

/// The two forms of slot as stored: 8 bytes a row, the id; or 16, the prefix and the
/// id.
#[test]
fn slots_are_stored_as_the_plan_says() {
    let (_c, _magoi, db) = setup_tables("tables_indexes_slots");
    let mut tx = db.begin().unwrap();
    let t = tx
        .create_table(&TableDef {
            name: "t",
            columns: &[Column::new("v", Type::Integer)],
            indexes: &[
                Index::new("v", &["v"]),
                Index::new("v_np", &["v"]).without_prefix(),
            ],
        })
        .unwrap();
    let a = tx.insert(&t, &[Value::Integer(-2)]).unwrap();
    let b = tx.insert(&t, &[Value::Integer(5)]).unwrap();
    let head = tx.commit().unwrap();
    let raw = db.partition().view_at(head.index).unwrap();
    let mut prefixed = Vec::new();
    for (v, row) in [(-2i64, a), (5, b)] {
        prefixed.extend_from_slice(&((v as u64) ^ (1 << 63)).to_be_bytes());
        prefixed.extend_from_slice(&row.to_be_bytes());
    }
    assert_eq!(raw.get(index_key(t.id(), 1)).unwrap(), prefixed);
    let plain: Vec<u8> = [a, b].iter().flat_map(|r| r.to_be_bytes()).collect();
    assert_eq!(raw.get(index_key(t.id(), 2)).unwrap(), plain);
}

#[test]
fn a_handle_without_a_collation_an_index_uses_cannot_read_it() {
    let (_c, _magoi, db) = setup_tables("tables_indexes_collations");
    let mut tx = db.begin().unwrap();
    let t = tx
        .create_table(&TableDef {
            name: "t",
            columns: &[Column::new("s", Type::Text).collate("nocase")],
            indexes: &[Index::new("s", &["s"])],
        })
        .unwrap();
    tx.insert(&t, &[Value::text("x")]).unwrap();
    tx.commit().unwrap();
    let bare = Db::with_collations(db.partition(), Collations::new().without("nocase")).unwrap();
    let view = bare.view().unwrap();
    assert!(matches!(
        model_err(view.index_from(&t, "s", &[])),
        Error::NoCollation(name) if name == "nocase"
    ));
}

/// `load_table` builds the records that creating the table and inserting each row
/// build: the rows record, every index and the large values, byte for byte.
#[test]
fn a_loaded_table_is_what_inserts_build() {
    let (_c, _magoi, db) = setup_tables("tables_indexes_load");
    let cols = columns();
    let idx = indexes();
    let mut rng = Rng::new(47);
    let mut rows: Vec<Vec<Value>> = Vec::new();
    while rows.len() < 120 {
        let row = random_row(&mut rng);
        if !row[6].is_null() && rows.iter().any(|r| r[6] == row[6]) {
            continue;
        }
        rows.push(row);
    }
    // The same indexes under names of their own: an index's name is unique in the
    // partition.
    let renamed: Vec<Index> = idx
        .iter()
        .map(|i| i.clone().renamed(format!("inserted_{}", i.name())))
        .collect();
    let mut tx = db.begin().unwrap();
    let def = |name, indexes| TableDef {
        name,
        columns: &cols,
        indexes,
    };
    let loaded = tx.load_table(&def("loaded", &idx), rows.clone()).unwrap();
    let inserted = tx.create_table(&def("inserted", &renamed)).unwrap();
    for (i, row) in rows.iter().enumerate() {
        assert_eq!(tx.insert(&inserted, row).unwrap(), i as u64 + 1);
    }
    let head = tx.commit().unwrap();
    let raw = db.partition().view_at(head.index).unwrap();
    let same = |a: RecordKey, b: RecordKey| {
        let (a, b) = (raw.get(a).unwrap(), raw.get(b).unwrap());
        assert!(!a.is_empty());
        assert_eq!(a, b);
    };
    same(rows_key(loaded.id()), rows_key(inserted.id()));
    for i in 1..=idx.len() as u16 {
        same(index_key(loaded.id(), i), index_key(inserted.id(), i));
    }
    let large = |t: u32| -> Vec<(u128, Vec<u8>)> {
        raw.keys(large_key(t, 0, 0)..=large_key(t, u16::MAX, u64::MAX))
            .map(|k| {
                let k = k.unwrap();
                (k.as_u128() & ((1 << 96) - 1), raw.get(k).unwrap())
            })
            .collect()
    };
    let large_loaded = large(loaded.id());
    assert!(!large_loaded.is_empty(), "some values are large");
    assert_eq!(large_loaded, large(inserted.id()));
    assert_eq!(
        raw.get(sequence_key(loaded.id())).unwrap(),
        raw.get(sequence_key(inserted.id())).unwrap()
    );
    // And it reads as the model says.
    let model: Rows = rows
        .into_iter()
        .enumerate()
        .map(|(i, r)| (i as u64 + 1, r))
        .collect();
    let view = db.view_at(head.index).unwrap();
    check(&view, &loaded, &model, &mut rng);
}

#[test]
fn a_load_that_would_break_a_unique_key_is_refused_and_changes_nothing() {
    let (_c, _magoi, db) = setup_tables("tables_indexes_load_unique");
    let mut tx = db.begin().unwrap();
    let rows = [1, 2, 3, 2].map(|v| vec![Value::Integer(v)]);
    let err = model_err(tx.load_table(
        &TableDef {
            name: "t",
            columns: &[Column::new("v", Type::Integer)],
            indexes: &[Index::new("v", &["v"]).unique()],
        },
        rows,
    ));
    assert!(matches!(err, Error::Duplicate { row: 2, .. }), "{err:?}");
    assert_eq!(tx.tables().unwrap(), Vec::<String>::new());
    let base = tx.base();
    assert_eq!(tx.commit().unwrap(), base);
}
