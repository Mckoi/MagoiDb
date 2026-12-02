//! A row's chosen columns (`docs/sql-new-reads-plan.md`, section 13): `Table::choose`, and
//! `get_of` and `rows_of` against `get` and `rows` for random choices, on a transaction with
//! its own changes and on a view; a large value chosen and not; a column added with a fill
//! value and one dropped; and a choice of another table or schema.

use super::support::{Sim, model_err, setup_tables, transact, value};
use crate::model::tables::store::loaded;
use crate::model::tables::{Column, Db, Error, Table, TableDef, Type, Value};
use crate::test_support::Rng;

fn columns() -> Vec<Column> {
    vec![
        Column::new("i", Type::Integer),
        Column::new("t", Type::Text),
        Column::new("x", Type::Blob),
        Column::new("b", Type::Boolean),
        Column::new("r", Type::Real),
        Column::new("n", Type::Text).collate("nocase"),
    ]
}

fn create(db: &Db<Sim>, name: &str) -> Table {
    let cols = columns();
    let mut tx = db.begin().unwrap();
    let table = tx
        .create_table(&TableDef {
            name,
            columns: &cols,
            indexes: &[],
        })
        .unwrap();
    tx.commit().unwrap();
    table
}

/// A random row, its TEXT and BLOB now and then past 255 bytes, so stored large.
fn random_row(rng: &mut Rng) -> Vec<Value> {
    columns()
        .iter()
        .map(|c| match (c.ty(), rng.one_in(5)) {
            (Type::Text, true) => Value::text("w".repeat(300 + rng.below(200) as usize)),
            (Type::Blob, true) => Value::blob(vec![7; 300 + rng.below(200) as usize]),
            (ty, _) => value(rng, ty, true),
        })
        .collect()
}

/// `values`, a row of `table`'s live columns, those named in `names`, in that order.
fn project(table: &Table, values: &[Value], names: &[&str]) -> Vec<Value> {
    (names.iter())
        .map(|name| {
            let i = table.columns().iter().position(|c| c.name() == *name);
            values[i.expect("a live column")].clone()
        })
        .collect()
}

/// Random choices of `table`'s columns, in any order, a column twice, or none, read by
/// `get_of` and `rows_of` of `reads` against `get` and `rows`, for ids that are and are not.
fn check<R: Reads>(reads: &R, table: &Table, rng: &mut Rng, top: u64) {
    let names: Vec<&str> = table.columns().iter().map(Column::name).collect();
    for _ in 0..150 {
        let chosen_names: Vec<&str> = (0..rng.below(names.len() as u64 + 2))
            .map(|_| names[rng.below(names.len() as u64) as usize])
            .collect();
        let chosen = table.choose(&chosen_names).unwrap();
        for _ in 0..5 {
            let id = rng.below(top + 3);
            let want = reads
                .get(table, id)
                .map(|v| project(table, &v, &chosen_names));
            assert_eq!(
                reads.get_of(table, &chosen, id),
                want,
                "{chosen_names:?} of {id}"
            );
        }
        let from = rng.below(top + 1);
        let want: Vec<(u64, Vec<Value>)> = (reads.rows(table, from).into_iter())
            .map(|(id, v)| (id, project(table, &v, &chosen_names)))
            .collect();
        assert_eq!(
            reads.rows_of(table, &chosen, from),
            want,
            "{chosen_names:?} from {from}"
        );
    }
}

/// The reads of a transaction and of a view, alike.
trait Reads {
    fn get(&self, table: &Table, id: u64) -> Option<Vec<Value>>;
    fn get_of(
        &self,
        table: &Table,
        chosen: &crate::model::tables::Chosen,
        id: u64,
    ) -> Option<Vec<Value>>;
    fn rows(&self, table: &Table, from: u64) -> Vec<(u64, Vec<Value>)>;
    fn rows_of(
        &self,
        table: &Table,
        chosen: &crate::model::tables::Chosen,
        from: u64,
    ) -> Vec<(u64, Vec<Value>)>;
}

macro_rules! reads {
    ($handle:ty) => {
        impl Reads for $handle {
            fn get(&self, table: &Table, id: u64) -> Option<Vec<Value>> {
                self.get(table, id).unwrap()
            }
            fn get_of(
                &self,
                table: &Table,
                chosen: &crate::model::tables::Chosen,
                id: u64,
            ) -> Option<Vec<Value>> {
                self.get_of(table, chosen, id).unwrap()
            }
            fn rows(&self, table: &Table, from: u64) -> Vec<(u64, Vec<Value>)> {
                self.rows(table, from)
                    .unwrap()
                    .map(Result::unwrap)
                    .collect()
            }
            fn rows_of(
                &self,
                table: &Table,
                chosen: &crate::model::tables::Chosen,
                from: u64,
            ) -> Vec<(u64, Vec<Value>)> {
                (self.rows_of(table, chosen, from).unwrap())
                    .map(Result::unwrap)
                    .collect()
            }
        }
    };
}

reads!(crate::model::tables::Tx<Sim>);
reads!(crate::model::tables::View<Sim>);

/// The chosen columns of 80 random rows, large values among them, against the whole rows: on
/// a view of them committed, and on a transaction that has since inserted, updated and
/// deleted some; a name no live column has refused.
#[test]
fn chosen_columns_read_as_the_whole_row_does() {
    let (_c, _magoi, db) = setup_tables("tables_chosen_columns");
    let t = create(&db, "t");
    let mut rng = Rng::new(0xc405);
    let rows: Vec<Vec<Value>> = (0..80).map(|_| random_row(&mut rng)).collect();
    let (ids, _) = transact(&db, |tx| {
        (rows.iter())
            .map(|row| tx.insert(&t, row))
            .collect::<Result<Vec<u64>, _>>()
    })
    .unwrap();
    let top = ids.iter().copied().max().unwrap();
    let view = db.view().unwrap();
    check(&view, &t, &mut rng, top);
    let mut tx = db.begin().unwrap();
    for _ in 0..10 {
        tx.insert(&t, &random_row(&mut rng)).unwrap();
    }
    for id in [ids[3], ids[17], ids[40]] {
        let row = random_row(&mut rng);
        let names: Vec<&str> = t.columns().iter().map(Column::name).collect();
        let assignments: Vec<(&str, Value)> = names.into_iter().zip(row).collect();
        tx.update(&t, id, &assignments).unwrap();
    }
    for id in [ids[5], ids[41]] {
        tx.delete(&t, id).unwrap();
    }
    check(&tx, &t, &mut rng, top + 12);
    assert!(matches!(
        t.choose(&["i", "nope"]),
        Err(Error::NoColumn(ref name)) if name == "nope"
    ));
}

/// A large value is read only where its column is chosen (the record read counted).
#[test]
fn a_large_value_not_chosen_is_not_read() {
    let (_c, _magoi, db) = setup_tables("tables_chosen_large");
    let t = create(&db, "t");
    let mut tx = db.begin().unwrap();
    let row = vec![
        Value::Integer(1),
        Value::text("t".repeat(400)),
        Value::blob(vec![9; 400]),
        Value::Boolean(true),
        Value::Real(0.5),
        Value::text("n"),
    ];
    let id = tx.insert(&t, &row).unwrap();
    tx.insert(&t, &row).unwrap();
    loaded();
    let small = t.choose(&["i", "b", "r", "n"]).unwrap();
    assert_eq!(
        tx.get_of(&t, &small, id).unwrap(),
        Some(vec![
            row[0].clone(),
            row[3].clone(),
            row[4].clone(),
            row[5].clone()
        ])
    );
    assert_eq!(tx.rows_of(&t, &small, 0).unwrap().count(), 2);
    assert_eq!(loaded(), 0);
    let text = t.choose(&["t"]).unwrap();
    assert_eq!(
        tx.get_of(&t, &text, id).unwrap(),
        Some(vec![row[1].clone()])
    );
    assert_eq!(loaded(), 1);
    let both = t.choose(&["x", "t", "x"]).unwrap();
    let got = tx.get_of(&t, &both, id).unwrap().unwrap();
    assert_eq!(got, vec![row[2].clone(), row[1].clone(), row[2].clone()]);
    assert_eq!(loaded(), 3);
    tx.get(&t, id).unwrap();
    assert_eq!(loaded(), 2);
    // None chosen: whether the row is there.
    let none = t.choose(&[]).unwrap();
    assert_eq!(tx.get_of(&t, &none, id).unwrap(), Some(Vec::new()));
    assert_eq!(tx.get_of(&t, &none, 99).unwrap(), None);
    assert_eq!(loaded(), 0);
}

/// A choice reads the columns of the schema it was made of: a column added reads its fill
/// value in the rows written before it, a dropped one is no longer chosen, and a choice of
/// another schema, or of another table, is refused as a stale handle is.
#[test]
fn a_choice_follows_its_tables_schema() {
    let (_c, _magoi, db) = setup_tables("tables_chosen_schema");
    let t = create(&db, "t");
    let u = create(&db, "u");
    let mut rng = Rng::new(0xc406);
    let mut tx = db.begin().unwrap();
    let rows: Vec<(u64, Vec<Value>)> = (0..10)
        .map(|_| {
            let row = random_row(&mut rng);
            (tx.insert(&t, &row).unwrap(), row)
        })
        .collect();
    tx.commit().unwrap();
    let old = t.choose(&["i", "b"]).unwrap();
    let mut tx = db.begin().unwrap();
    let t2 = (tx.add_column(&t, &Column::new("z", Type::Integer), &Value::Integer(7))).unwrap();
    let (id, row) = &rows[3];
    // A choice of the schema before is stale.
    assert!(matches!(
        model_err(tx.get_of(&t2, &old, *id)),
        Error::TableChanged(_)
    ));
    let added = t2.choose(&["z", "i"]).unwrap();
    assert_eq!(
        tx.get_of(&t2, &added, *id).unwrap(),
        Some(vec![Value::Integer(7), row[0].clone()])
    );
    let t3 = tx.drop_column(&t2, "b").unwrap();
    assert!(matches!(t3.choose(&["b"]), Err(Error::NoColumn(_))));
    let live = t3.choose(&["n", "z", "i"]).unwrap();
    assert_eq!(
        tx.get_of(&t3, &live, *id).unwrap(),
        Some(vec![row[5].clone(), Value::Integer(7), row[0].clone()])
    );
    let all: Vec<(u64, Vec<Value>)> = tx
        .rows_of(&t3, &live, 0)
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(all.len(), rows.len());
    // The old handle is stale; a choice of another table is refused.
    assert!(matches!(
        model_err(tx.get_of(&t2, &added, *id)),
        Error::TableChanged(_)
    ));
    let of_u = u.choose(&["i"]).unwrap();
    assert!(matches!(
        model_err(tx.get_of(&t3, &of_u, *id)),
        Error::TableChanged(_)
    ));
    assert!(matches!(
        model_err(tx.rows_of(&t3, &of_u, 0).map(|_| ())),
        Error::TableChanged(_)
    ));
}
