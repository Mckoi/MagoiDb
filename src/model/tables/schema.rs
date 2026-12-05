//! Table definitions, the schema's encoding, and the set of collations.
//!
//! **A schema** is one record a table, at its schema key, read whole:
//!
//! ```text
//! schema = [layout u8][next column id u16][next index id u16][name]
//!          [column count u16][column]* [index count u16][index]*
//! column = [id u16][type u8][flags u8][name][collation][fill value]
//! index  = [id u16][flags u8][name][column count u8][column id u16]*
//! name   = [length u8][UTF-8 bytes]
//! ```
//!
//! The numbers are big-endian. A collation is a name as a table's name is, empty for a
//! column that is not TEXT. Types are 0 INTEGER, 1 REAL, 2 TEXT, 3 BLOB, 4 BOOLEAN;
//! layouts are 0 for rows. A column's flags are 1 nullable, 2 dropped and 4 a fill
//! value, which follows the collation only with its flag, encoded as a row holds a
//! value of the column's type, never large. An index's flags are 1 unique, 2 primary,
//! 4 a prefix in each slot and 8 a constraint's (set for a primary key, and only on a
//! unique index), and its columns are named by id, in the index's order.
//!
//! **Slots** (`docs/schema-change-plan.md`, section 4). The columns are the table's
//! slots, every column made, in the order made: slot `i` (from 0 here) holds the
//! column of id `i + 1`, so the next column id is always one past the last slot. A
//! dropped column keeps its slot, with its type, name and fill value, so that rows
//! written before the drop still read; nothing else of it is used, and no index names
//! it. The live columns, those not dropped, are what the handle shows, in slot order.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use super::index::compare_value;
use super::store::{Layout, Shape};
use super::value::{
    Cell, ROW_ID_BYTES, SLOTS_BYTES, VERSION_BYTES, decode_cell, encode_body, encode_value,
    escaped_len,
};
use super::{Error, INLINE_MAX, MAX_ROW, Type, Value};
use crate::collections::{AsciiCaseInsensitive, Bytewise, Collation};

/// The longest name of a table, a column, an index or a collation, in bytes.
pub const MAX_NAME: usize = 255;

/// The collation a TEXT column has unless it names another.
pub const DEFAULT_COLLATION: &str = "binary";

/// The most slots a table has over its life, dropped columns counted: a row of NULLs
/// must fit in [`MAX_ROW`] with its row id, version, count and null bits, each byte of
/// the null bits taking two once escaped.
pub(crate) const MAX_SLOTS: usize = (MAX_ROW - ROW_ID_BYTES - VERSION_BYTES - SLOTS_BYTES) / 2 * 8;

/// A column of a table being defined: a name, a type, whether it may hold NULL, and for
/// TEXT a collation's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    name: String,
    ty: Type,
    nullable: bool,
    collation: Option<String>,
}

impl Column {
    /// A nullable column. A TEXT column has the collation [`DEFAULT_COLLATION`] unless
    /// [`collate`](Self::collate) names another.
    pub fn new(name: impl Into<String>, ty: Type) -> Self {
        Self {
            name: name.into(),
            ty,
            nullable: true,
            collation: None,
        }
    }

    /// The same column, refusing NULL.
    pub fn not_null(self) -> Self {
        Self {
            nullable: false,
            ..self
        }
    }

    /// The same column with the collation `name`, which must be in the [`Collations`]
    /// the handle has. TEXT only.
    pub fn collate(self, name: impl Into<String>) -> Self {
        Self {
            collation: Some(name.into()),
            ..self
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn ty(&self) -> Type {
        self.ty
    }

    pub fn is_nullable(&self) -> bool {
        self.nullable
    }

    /// The collation's name: for a TEXT column of a stored table, always one.
    pub fn collation(&self) -> Option<&str> {
        self.collation.as_deref()
    }
}

/// An index of a table being defined: a name, its columns in order, whether it is
/// unique or the table's primary key, whether a constraint made it, and its slots'
/// form.
///
/// A slot holds a row id, and in some indexes a prefix of the value of the index's
/// first column before it, which settles most comparisons without reading the row. An
/// index whose first column is INTEGER, REAL or BOOLEAN has the prefix unless
/// [`without_prefix`](Self::without_prefix) refuses it; one on TEXT or BLOB has it only
/// if [`with_prefix`](Self::with_prefix) asks, and for TEXT only if the column's
/// collation can make one.
///
/// **The constraint mark** says that a key constraint made the index: a primary key,
/// or a unique key ([`unique_key`](Self::unique_key)), as against an index made unique
/// with [`unique`](Self::unique). It is stored, and shown by
/// [`is_constraint`](Self::is_constraint); the model enforces nothing by it, and
/// `drop_index` drops a marked index as any other. The SQL layer refuses `DROP INDEX`
/// of one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Index {
    name: String,
    columns: Vec<String>,
    unique: bool,
    primary: bool,
    constraint: bool,
    prefix: Option<bool>,
}

impl Index {
    /// An index that is not unique, on `columns`, in that order.
    pub fn new(name: impl Into<String>, columns: &[&str]) -> Self {
        Self {
            name: name.into(),
            columns: columns.iter().map(|c| c.to_string()).collect(),
            unique: false,
            primary: false,
            constraint: false,
            prefix: None,
        }
    }

    /// The table's primary key: unique, on columns that are not nullable, and marked a
    /// constraint's. A table has at most one.
    pub fn primary(name: impl Into<String>, columns: &[&str]) -> Self {
        Self {
            unique: true,
            primary: true,
            constraint: true,
            ..Self::new(name, columns)
        }
    }

    /// A unique key: an index unique as [`unique`](Self::unique) makes one, and marked
    /// a constraint's.
    pub fn unique_key(name: impl Into<String>, columns: &[&str]) -> Self {
        Self {
            unique: true,
            constraint: true,
            ..Self::new(name, columns)
        }
    }

    /// The same index, unique: no two rows with the same values in its columns, but
    /// for rows with a NULL in one, which are never equal to another.
    pub fn unique(self) -> Self {
        Self {
            unique: true,
            ..self
        }
    }

    /// The same index with a prefix of the value in each slot.
    pub fn with_prefix(self) -> Self {
        Self {
            prefix: Some(true),
            ..self
        }
    }

    /// The same index with row ids alone in its slots.
    pub fn without_prefix(self) -> Self {
        Self {
            prefix: Some(false),
            ..self
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The columns' names, in the index's order.
    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    pub fn is_unique(&self) -> bool {
        self.unique
    }

    pub fn is_primary(&self) -> bool {
        self.primary
    }

    /// Whether a key constraint made the index: true for a primary key and for a
    /// [`unique_key`](Self::unique_key), false for any other.
    pub fn is_constraint(&self) -> bool {
        self.constraint
    }

    /// Whether the slots hold a prefix: for an index of a stored table, always known;
    /// for one being defined, `None` until the table is created, unless it said.
    pub fn has_prefix(&self) -> Option<bool> {
        self.prefix
    }

    /// The same index under another name, for the tests that give two tables of one
    /// partition the same indexes: an index's name is unique in the partition.
    #[cfg(test)]
    pub(crate) fn renamed(self, name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..self
        }
    }
}

/// What `create_table` is given: the table's name, its columns in order, and its
/// indexes.
#[derive(Debug, Clone, Copy)]
pub struct TableDef<'a> {
    pub name: &'a str,
    pub columns: &'a [Column],
    pub indexes: &'a [Index],
}

/// An index as a schema stores it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredIndex {
    pub(crate) id: u16,
    /// Its definition, with `prefix` decided.
    pub(crate) def: Index,
    /// Its columns' slots, in the index's order.
    pub(crate) positions: Vec<usize>,
}

impl StoredIndex {
    pub(crate) fn prefixed(&self) -> bool {
        self.def.prefix == Some(true)
    }
}

/// A column's place in a stored row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Slot {
    /// The column, a TEXT column's collation filled in.
    pub(crate) column: Column,
    pub(crate) dropped: bool,
    /// What the column holds in a row written before it was added.
    pub(crate) fill: Option<Value>,
}

/// A table's schema as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Schema {
    pub(crate) name: String,
    pub(crate) layout: Layout,
    pub(crate) next_column: u16,
    pub(crate) next_index: u16,
    /// Every slot, in slot order: slot `i` holds the column of id `i + 1`.
    pub(crate) slots: Vec<Slot>,
    /// The live columns, in slot order: what the handle shows.
    pub(crate) live: Vec<Column>,
    /// The slot of each live column, in slot order.
    pub(crate) live_slots: Vec<usize>,
    /// The indexes, in the order defined.
    pub(crate) indexes: Vec<StoredIndex>,
}

impl Schema {
    /// The schema of a new table, its column ids and index ids given out from 1, or
    /// the reason it is refused.
    pub(crate) fn define(def: &TableDef<'_>, collations: &Collations) -> Result<Self, Error> {
        check_name(def.name, "a table's name is 1 to 255 bytes")?;
        if def.columns.is_empty() {
            return Err(Error::BadDefinition("a table has at least one column"));
        }
        if def.columns.len() > MAX_SLOTS {
            return Err(Error::BadDefinition("too many columns for a row to fit"));
        }
        let mut slots = Vec::with_capacity(def.columns.len());
        for (i, column) in def.columns.iter().enumerate() {
            check_name(&column.name, "a column's name is 1 to 255 bytes")?;
            if def.columns[..i].iter().any(|c| c.name == column.name) {
                return Err(Error::DuplicateColumn(column.name.clone()));
            }
            slots.push(Slot {
                column: checked_column(column, collations)?,
                dropped: false,
                fill: None,
            });
        }
        let mut schema = Self::of_slots(def.name.to_string(), Layout::Rows, slots, 1, Vec::new());
        schema.check_smallest()?;
        if def.indexes.len() >= usize::from(u16::MAX) {
            return Err(Error::BadDefinition("too many indexes"));
        }
        for index in def.indexes {
            schema.add_index(index, collations)?;
        }
        Ok(schema)
    }

    /// A schema of these slots and indexes, with its live columns worked out and the
    /// next column id one past the last slot.
    fn of_slots(
        name: String,
        layout: Layout,
        slots: Vec<Slot>,
        next_index: u16,
        indexes: Vec<StoredIndex>,
    ) -> Self {
        let live_slots: Vec<usize> = (0..slots.len()).filter(|&i| !slots[i].dropped).collect();
        let live = live_slots
            .iter()
            .map(|&i| slots[i].column.clone())
            .collect();
        Self {
            name,
            layout,
            next_column: id_of(slots.len()),
            next_index,
            slots,
            live,
            live_slots,
            indexes,
        }
    }

    /// Refuses a schema whose smallest row does not fit: NULL in a dropped slot and
    /// wherever a column allows it, otherwise the shortest value of its type.
    fn check_smallest(&self) -> Result<(), Error> {
        let smallest: Vec<Cell> = self
            .slots
            .iter()
            .map(|slot| {
                let c = &slot.column;
                Cell::Value(match (slot.dropped || c.nullable, c.ty) {
                    (true, _) => Value::Null,
                    (false, Type::Integer) => Value::Integer(0),
                    (false, Type::Real) => Value::Real(0.0),
                    (false, Type::Boolean) => Value::Boolean(false),
                    (false, Type::Text) => Value::Text(String::new()),
                    (false, Type::Blob) => Value::Blob(Vec::new()),
                })
            })
            .collect();
        let types: Vec<Type> = self.slots.iter().map(|s| s.column.ty).collect();
        let ids: Vec<u16> = (0..self.slots.len()).map(id_of).collect();
        let body = encode_body(1, &smallest, &types, &ids)?;
        if ROW_ID_BYTES + escaped_len(&body) > MAX_ROW {
            return Err(Error::BadDefinition(
                "the smallest row of these columns does not fit",
            ));
        }
        Ok(())
    }

    /// Adds an index, with the next index id, checked as `create_table` checks one.
    pub(crate) fn add_index(
        &mut self,
        index: &Index,
        collations: &Collations,
    ) -> Result<(), Error> {
        check_name(&index.name, "an index's name is 1 to 255 bytes")?;
        if self.indexes.iter().any(|i| i.def.name == index.name) {
            return Err(Error::BadDefinition("two indexes of one name"));
        }
        if self.next_index == u16::MAX {
            return Err(Error::BadDefinition("too many indexes"));
        }
        if index.columns.is_empty() || index.columns.len() > usize::from(u8::MAX) {
            return Err(Error::BadDefinition("an index has 1 to 255 columns"));
        }
        let mut positions = Vec::new();
        for (i, name) in index.columns.iter().enumerate() {
            let Some(position) = self.position(name) else {
                return Err(Error::NoColumn(name.clone()));
            };
            if index.columns[..i].contains(name) {
                return Err(Error::BadDefinition("an index names a column twice"));
            }
            if index.primary && self.slots[position].column.nullable {
                return Err(Error::BadDefinition(
                    "a primary key's columns are not nullable",
                ));
            }
            positions.push(position);
        }
        if index.primary && self.indexes.iter().any(|i| i.def.primary) {
            return Err(Error::BadDefinition("a table has at most one primary key"));
        }
        let first = &self.slots[positions[0]].column;
        let prefix = match (first.ty, index.prefix) {
            (Type::Integer | Type::Real | Type::Boolean, asked) => asked.unwrap_or(true),
            (Type::Blob, asked) => asked.unwrap_or(false),
            (Type::Text, Some(true)) => {
                let collation = first.collation.as_deref().expect("TEXT has one");
                if collations.prefix(collation).is_none() {
                    return Err(Error::BadDefinition("the collation gives no prefix"));
                }
                true
            }
            (Type::Text, _) => false,
        };
        let mut def = index.clone();
        def.prefix = Some(prefix);
        def.unique |= def.primary;
        def.constraint |= def.primary;
        self.indexes.push(StoredIndex {
            id: self.next_index,
            def,
            positions,
        });
        self.next_index += 1;
        Ok(())
    }

    /// The schema with `column` added in the next slot, holding `fill` in every row
    /// written before it (`Value::Null` gives none). Refused, as `add_column` documents
    /// it: a name a live column has ([`Error::DuplicateColumn`]), a fill value of
    /// another type ([`Error::WrongValue`]), NULL for a NOT NULL column
    /// ([`Error::NotNull`]), a TEXT or BLOB fill value over [`INLINE_MAX`] bytes, no
    /// slot left, or a smallest row that no longer fits ([`Error::BadDefinition`]), and
    /// a collation as `create_table` refuses one.
    pub(crate) fn with_column(
        &self,
        column: &Column,
        fill: &Value,
        collations: &Collations,
    ) -> Result<Self, Error> {
        check_name(&column.name, "a column's name is 1 to 255 bytes")?;
        if self.position(&column.name).is_some() {
            return Err(Error::DuplicateColumn(column.name.clone()));
        }
        let column = checked_column(column, collations)?;
        if self.slots.len() >= MAX_SLOTS {
            return Err(Error::BadDefinition("no slot left in the table"));
        }
        let id = id_of(self.slots.len());
        let fill = match fill.type_of() {
            None if !column.nullable => return Err(Error::NotNull(column.name.clone())),
            None => None,
            Some(ty) if ty != column.ty => {
                return Err(Error::WrongValue {
                    column: id,
                    expected: column.ty,
                });
            }
            Some(_) => Some(fill.clone()),
        };
        if fill.as_ref().is_some_and(|fill| {
            matches!(fill, Value::Stored(_))
                || fill.string_bytes().is_some_and(|b| b.len() > INLINE_MAX)
        }) {
            return Err(Error::BadDefinition("a fill value is at most 255 bytes"));
        }
        let mut slots = self.slots.clone();
        slots.push(Slot {
            column,
            dropped: false,
            fill,
        });
        let schema = Self::of_slots(
            self.name.clone(),
            self.layout,
            slots,
            self.next_index,
            self.indexes.clone(),
        );
        schema.check_smallest()?;
        Ok(schema)
    }

    /// The schema with the live column `name` dropped: its slot kept and marked.
    /// Refused if there is no such column ([`Error::NoColumn`]), an index names it
    /// ([`Error::ColumnInUse`]), or it is the last live column
    /// ([`Error::BadDefinition`]).
    pub(crate) fn without_column(&self, name: &str) -> Result<Self, Error> {
        let Some(slot) = self.position(name) else {
            return Err(Error::NoColumn(name.to_string()));
        };
        if let Some(index) = self.indexes.iter().find(|i| i.positions.contains(&slot)) {
            return Err(Error::ColumnInUse {
                column: name.to_string(),
                index: index.def.name.clone(),
            });
        }
        if self.live.len() == 1 {
            return Err(Error::BadDefinition("a table has at least one column"));
        }
        let mut slots = self.slots.clone();
        slots[slot].dropped = true;
        Ok(Self::of_slots(
            self.name.clone(),
            self.layout,
            slots,
            self.next_index,
            self.indexes.clone(),
        ))
    }

    /// The schema with `index` added, checked as `create_table` checks one, and the new
    /// index's id.
    pub(crate) fn with_index(
        &self,
        index: &Index,
        collations: &Collations,
    ) -> Result<(Self, u16), Error> {
        let mut schema = self.clone();
        schema.add_index(index, collations)?;
        let id = schema.indexes.last().expect("just added").id;
        Ok((schema, id))
    }

    /// The schema without the index named `name`, and that index's id. Refused if there
    /// is none ([`Error::NoIndex`]).
    pub(crate) fn without_index(&self, name: &str) -> Result<(Self, u16), Error> {
        let Some(at) = self.indexes.iter().position(|i| i.def.name == name) else {
            return Err(Error::NoIndex(name.to_string()));
        };
        let mut schema = self.clone();
        let index = schema.indexes.remove(at);
        Ok((schema, index.id))
    }

    /// Whether this schema follows from `old` by the changes the handle makes
    /// (`docs/schema-change-plan.md`, section 7, step 2): the same name and layout;
    /// every old slot there with the same column and fill value, a dropped mark added or
    /// kept; new slots after them, each nullable or with a fill value; the live
    /// columns' names distinct; every old index as it was or gone; and new indexes with
    /// ids from the old schema's next, their names distinct.
    pub(crate) fn follows_from(&self, old: &Schema) -> bool {
        if self.name != old.name
            || self.layout != old.layout
            || self.slots.len() < old.slots.len()
            || self.next_index < old.next_index
        {
            return false;
        }
        for (o, n) in old.slots.iter().zip(&self.slots) {
            if o.column != n.column || o.fill != n.fill || (o.dropped && !n.dropped) {
                return false;
            }
        }
        if self.slots[old.slots.len()..]
            .iter()
            .any(|n| !n.column.nullable && n.fill.is_none())
        {
            return false;
        }
        for (i, column) in self.live.iter().enumerate() {
            if self.live[..i].iter().any(|c| c.name == column.name) {
                return false;
            }
        }
        for (i, index) in self.indexes.iter().enumerate() {
            if self.indexes[..i]
                .iter()
                .any(|j| j.def.name == index.def.name)
            {
                return false;
            }
            let kept = match old.indexes.iter().find(|o| o.id == index.id) {
                Some(o) => o == index,
                None => index.id >= old.next_index && index.id < self.next_index,
            };
            if !kept {
                return false;
            }
        }
        true
    }

    /// What the store needs of the table `table`.
    pub(crate) fn shape(&self, table: u32) -> Shape {
        let columns: Vec<(u16, Type)> = self
            .slots
            .iter()
            .enumerate()
            .map(|(i, s)| (id_of(i), s.column.ty))
            .collect();
        let fills = self.slots.iter().map(|s| s.fill.clone()).collect();
        Shape::new(table, self.layout, &columns).with_fills(fills)
    }

    /// The column id of slot `slot`.
    pub(crate) fn id_of(&self, slot: usize) -> u16 {
        id_of(slot)
    }

    /// The slot of the live column named `name`.
    pub(crate) fn position(&self, name: &str) -> Option<usize> {
        self.live_slots
            .iter()
            .copied()
            .find(|&i| self.slots[i].column.name == name)
    }

    /// The index named `name`.
    pub(crate) fn index(&self, name: &str) -> Option<&StoredIndex> {
        self.indexes.iter().find(|i| i.def.name == name)
    }

    /// Refuses a value of another type than the column's in slot `slot`, or a NULL in
    /// a column that is not nullable.
    pub(crate) fn check_value(&self, slot: usize, value: &Value) -> Result<(), Error> {
        let column = &self.slots[slot].column;
        match value.type_of() {
            None if !column.nullable => Err(Error::NotNull(column.name.clone())),
            Some(ty) if ty != column.ty => Err(Error::WrongValue {
                column: id_of(slot),
                expected: column.ty,
            }),
            _ => Ok(()),
        }
    }

    /// Refuses a whole row, a value for each live column: the number of values, then
    /// each as [`check_value`](Self::check_value) does.
    pub(crate) fn check_row(&self, values: &[Value]) -> Result<(), Error> {
        if values.len() != self.live.len() {
            return Err(Error::ColumnCount {
                given: values.len(),
                expected: self.live.len(),
            });
        }
        for (&slot, value) in self.live_slots.iter().zip(values) {
            self.check_value(slot, value)?;
        }
        Ok(())
    }

    /// A row's values for every slot, from its values for the live columns: NULL in
    /// each dropped slot.
    pub(crate) fn expand(&self, values: &[Value]) -> Vec<Value> {
        debug_assert_eq!(values.len(), self.live.len());
        let mut out = vec![Value::Null; self.slots.len()];
        for (&slot, value) in self.live_slots.iter().zip(values) {
            out[slot] = value.clone();
        }
        out
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = vec![self.layout.code()];
        out.extend_from_slice(&self.next_column.to_be_bytes());
        out.extend_from_slice(&self.next_index.to_be_bytes());
        put_name(&self.name, &mut out);
        let n = u16::try_from(self.slots.len()).expect("at most MAX_SLOTS slots");
        out.extend_from_slice(&n.to_be_bytes());
        for (i, slot) in self.slots.iter().enumerate() {
            let column = &slot.column;
            out.extend_from_slice(&id_of(i).to_be_bytes());
            out.push(type_code(column.ty));
            out.push(
                u8::from(column.nullable)
                    | u8::from(slot.dropped) << 1
                    | u8::from(slot.fill.is_some()) << 2,
            );
            put_name(&column.name, &mut out);
            put_name(column.collation.as_deref().unwrap_or(""), &mut out);
            if let Some(fill) = &slot.fill {
                encode_value(fill, &mut out);
            }
        }
        let n = u16::try_from(self.indexes.len()).expect("at most u16::MAX indexes");
        out.extend_from_slice(&n.to_be_bytes());
        for index in &self.indexes {
            out.extend_from_slice(&index.id.to_be_bytes());
            out.push(
                u8::from(index.def.unique)
                    | u8::from(index.def.primary) << 1
                    | u8::from(index.prefixed()) << 2
                    | u8::from(index.def.constraint) << 3,
            );
            put_name(&index.def.name, &mut out);
            out.push(u8::try_from(index.positions.len()).expect("checked"));
            for &position in &index.positions {
                out.extend_from_slice(&id_of(position).to_be_bytes());
            }
        }
        out
    }

    /// The schema `bytes` hold: `None` if they do not read as one, or have bytes left
    /// over. A column whose id is not its slot's, a fill value that is not of its
    /// column's type, a next column id that is not one past the last slot, an index
    /// that names a dropped column, the constraint mark on an index that is not unique,
    /// and a primary key without it, are refused.
    pub(crate) fn decode(bytes: &[u8]) -> Option<Self> {
        let mut r = bytes;
        let layout = Layout::from_code(take_u8(&mut r)?)?;
        let next_column = take_u16(&mut r)?;
        let next_index = take_u16(&mut r)?;
        let name = take_name(&mut r)?;
        let n = usize::from(take_u16(&mut r)?);
        if n > MAX_SLOTS || next_column != id_of(n) {
            return None;
        }
        let mut slots = Vec::new();
        for i in 0..n {
            if take_u16(&mut r)? != id_of(i) {
                return None;
            }
            let ty = type_from_code(take_u8(&mut r)?)?;
            let flags = take_u8(&mut r)?;
            if flags >> 3 != 0 {
                return None;
            }
            let name = take_name(&mut r)?;
            let collation = take_name(&mut r)?;
            let collation = match (ty, collation.is_empty()) {
                (Type::Text, false) => Some(collation),
                (_, true) if ty != Type::Text => None,
                _ => return None,
            };
            let fill = if flags & 4 != 0 {
                match decode_cell(ty, &mut r)? {
                    Cell::Value(value)
                        if value.string_bytes().is_none_or(|b| b.len() <= INLINE_MAX) =>
                    {
                        Some(value)
                    }
                    _ => return None,
                }
            } else {
                None
            };
            slots.push(Slot {
                column: Column {
                    name,
                    ty,
                    nullable: flags & 1 != 0,
                    collation,
                },
                dropped: flags & 2 != 0,
                fill,
            });
        }
        let n = take_u16(&mut r)?;
        let mut indexes = Vec::new();
        for _ in 0..n {
            let id = take_u16(&mut r)?;
            let flags = take_u8(&mut r)?;
            let (unique, primary, constraint) = (flags & 1 != 0, flags & 2 != 0, flags & 8 != 0);
            if flags >> 4 != 0 || (constraint && !unique) || (primary && !constraint) {
                return None;
            }
            let name = take_name(&mut r)?;
            let count = take_u8(&mut r)?;
            let mut positions = Vec::new();
            let mut names = Vec::new();
            for _ in 0..count {
                let slot = usize::from(take_u16(&mut r)?).checked_sub(1)?;
                let column = slots.get(slot)?;
                if column.dropped {
                    return None;
                }
                positions.push(slot);
                names.push(column.column.name.clone());
            }
            if positions.is_empty() {
                return None;
            }
            indexes.push(StoredIndex {
                id,
                def: Index {
                    name,
                    columns: names,
                    unique,
                    primary,
                    constraint,
                    prefix: Some(flags & 4 != 0),
                },
                positions,
            });
        }
        r.is_empty()
            .then(|| Self::of_slots(name, layout, slots, next_index, indexes))
    }
}

/// The column id of slot `slot`, from 0: the slot's number from 1.
fn id_of(slot: usize) -> u16 {
    u16::try_from(slot + 1).expect("at most MAX_SLOTS slots")
}

/// A column checked as `create_table` checks one, its collation filled in: a
/// collation on TEXT only, of 1 to 255 bytes, known to `collations`. The caller checks
/// the name.
fn checked_column(column: &Column, collations: &Collations) -> Result<Column, Error> {
    let mut column = column.clone();
    match (column.ty, &column.collation) {
        (Type::Text, None) => column.collation = Some(DEFAULT_COLLATION.to_string()),
        (Type::Text, Some(name)) => {
            check_name(name, "a collation's name is 1 to 255 bytes")?;
            if !collations.contains(name) {
                return Err(Error::NoCollation(name.clone()));
            }
        }
        (_, Some(_)) => {
            return Err(Error::BadDefinition("a collation is for TEXT columns"));
        }
        (_, None) => {}
    }
    Ok(column)
}

fn check_name(name: &str, why: &'static str) -> Result<(), Error> {
    if name.is_empty() || name.len() > MAX_NAME {
        return Err(Error::BadDefinition(why));
    }
    Ok(())
}

fn type_code(ty: Type) -> u8 {
    match ty {
        Type::Integer => 0,
        Type::Real => 1,
        Type::Text => 2,
        Type::Blob => 3,
        Type::Boolean => 4,
    }
}

fn type_from_code(code: u8) -> Option<Type> {
    Some(match code {
        0 => Type::Integer,
        1 => Type::Real,
        2 => Type::Text,
        3 => Type::Blob,
        4 => Type::Boolean,
        _ => return None,
    })
}

fn put_name(name: &str, out: &mut Vec<u8>) {
    out.push(u8::try_from(name.len()).expect("names are checked"));
    out.extend_from_slice(name.as_bytes());
}

fn take_u8(r: &mut &[u8]) -> Option<u8> {
    let (&b, rest) = r.split_first()?;
    *r = rest;
    Some(b)
}

fn take_u16(r: &mut &[u8]) -> Option<u16> {
    let bytes = r.get(..2)?;
    *r = &r[2..];
    Some(u16::from_be_bytes(bytes.try_into().ok()?))
}

fn take_name(r: &mut &[u8]) -> Option<String> {
    let len = usize::from(take_u8(r)?);
    let bytes = r.get(..len)?;
    *r = &r[len..];
    String::from_utf8(bytes.to_vec()).ok()
}

/// A collation's order, shared.
pub(crate) type Order = Arc<dyn Collation + Send + Sync>;

/// A function that makes a collation's prefix of a string: 8 bytes such that a string
/// whose prefix is below another's as bytes is below it in the collation's order.
/// Equal prefixes say nothing.
pub(crate) type PrefixFn = Arc<dyn Fn(&str) -> [u8; 8] + Send + Sync>;

/// A function that gives a collation's end of a stem: a string above every string
/// that begins with the stem, or `None` if no string is above them all
/// ([`Collations::with_stem_end`]).
type StemEndFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

#[derive(Clone)]
struct Entry {
    order: Order,
    prefix: Option<PrefixFn>,
    stem_end: Option<StemEndFn>,
}

/// The collations a handle and a merge function know, by name: `"binary"`
/// ([`Bytewise`]) and `"nocase"` ([`AsciiCaseInsensitive`]) to begin with, each with a
/// prefix function and an end function, and any the application adds. A schema stores
/// a collation's name, and the code is found here, so the clients and the partition
/// servers must have the same set ([`register_with`](super::register_with)). A
/// collation's order, and its prefix function, must never change once an index uses
/// it: nothing can check it.
#[derive(Clone)]
pub struct Collations {
    set: BTreeMap<String, Entry>,
}

impl Collations {
    /// The two collations of the library. `"binary"`'s prefix is a string's first 8
    /// bytes, and `"nocase"`'s the first 8 with ASCII letters in lower case, each
    /// padded with zeros. Each has an end function ([`with_stem_end`](Self::with_stem_end)):
    /// `"binary"`'s steps the stem's last character to the next code point, the
    /// surrogates passed over, and drops a last U+10FFFF to step the one before;
    /// `"nocase"`'s does the same to the stem with its ASCII letters in lower case.
    pub fn new() -> Self {
        Self {
            set: BTreeMap::new(),
        }
        .with_prefix("binary", Bytewise, |s: &str| first_eight(s.bytes()))
        .with_stem_end("binary", binary_stem_end)
        .with_prefix("nocase", AsciiCaseInsensitive, |s: &str| {
            first_eight(s.bytes().map(|b| b.to_ascii_lowercase()))
        })
        .with_stem_end("nocase", |s: &str| binary_stem_end(&s.to_ascii_lowercase()))
    }

    /// The same set with `collation` under `name`, with no prefix function and no end
    /// function, in place of any there: an index on a TEXT column of this collation
    /// cannot ask for a prefix.
    pub fn with(
        mut self,
        name: impl Into<String>,
        collation: impl Collation + Send + Sync + 'static,
    ) -> Self {
        self.set.insert(
            name.into(),
            Entry {
                order: Arc::new(collation),
                prefix: None,
                stem_end: None,
            },
        );
        self
    }

    /// The same set with `collation` under `name`, and `prefix`, its prefix function,
    /// in place of any there, with no end function. If `prefix(a)` is below `prefix(b)`
    /// as bytes, `a` must be below `b` in the collation's order; all zeros is always a
    /// correct prefix.
    pub fn with_prefix(
        mut self,
        name: impl Into<String>,
        collation: impl Collation + Send + Sync + 'static,
        prefix: impl Fn(&str) -> [u8; 8] + Send + Sync + 'static,
    ) -> Self {
        self.set.insert(
            name.into(),
            Entry {
                order: Arc::new(collation),
                prefix: Some(Arc::new(prefix)),
                stem_end: None,
            },
        );
        self
    }

    /// The same set with `stem_end` as the end function of the collation `name`, which
    /// must be in the set (it panics otherwise); a later [`with`](Self::with) or
    /// [`with_prefix`](Self::with_prefix) of the name drops it. The SQL layer reads a
    /// `LIKE` pattern's stem, its characters before the first wildcard, as one range of
    /// an index through it ([`stem_end`](Self::stem_end)).
    ///
    /// Its contract is the collation's author's to keep, and nothing can check it. A
    /// string *begins with* a stem when it has at least as many characters and each of
    /// its first ones is equal to the stem's, compared as strings of one character in
    /// the collation. Every string that begins with the stem must be at or above the
    /// stem in the collation's order, and below `stem_end(stem)` where that gives a
    /// string: `None` says no string is above them all. The range may hold other strings
    /// too; it may not lose one that begins with the stem.
    pub fn with_stem_end(
        mut self,
        name: &str,
        stem_end: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        let entry = self
            .set
            .get_mut(name)
            .unwrap_or_else(|| panic!("no collation {name:?} to give an end function"));
        entry.stem_end = Some(Arc::new(stem_end));
        self
    }

    pub fn contains(&self, name: &str) -> bool {
        self.set.contains_key(name)
    }

    /// The same set without the collation `name`, for the tests.
    #[cfg(test)]
    pub(crate) fn without(mut self, name: &str) -> Self {
        self.set.remove(name);
        self
    }

    /// The collation named `name`.
    pub(crate) fn get(&self, name: &str) -> Option<&Order> {
        self.set.get(name).map(|e| &e.order)
    }

    /// How `a` and `b` compare in an index on a column of their type: NULL first,
    /// INTEGERs as numbers, REALs by `total_cmp`, BOOLEAN false first, BLOBs as
    /// bytes, and TEXT by the collation named `collation`, or as bytes with `None`.
    /// `None` if the two are of two types, or are TEXT and the set has no collation
    /// of that name, or the bytes of one are not in memory ([`Value::Stored`]). A collation
    /// named for values that are not TEXT is not looked up.
    ///
    /// It is the order the indexes of `tables` keep, given a collation's name: the SQL
    /// layer compares values with it, so that a comparison and an index agree.
    pub fn compare(&self, collation: Option<&str>, a: &Value, b: &Value) -> Option<Ordering> {
        let order = match (a, b) {
            (Value::Text(_), Value::Text(_)) => match collation {
                Some(name) => Some(self.get(name)?.as_ref()),
                None => None,
            },
            (Value::Stored(_), _) | (_, Value::Stored(_)) => return None,
            _ if a.is_null() || b.is_null() || a.type_of() == b.type_of() => None,
            _ => return None,
        };
        Some(compare_value(order, a, b))
    }

    /// How the strings `a` and `b` compare in the collation named `name`: what
    /// [`compare`](Self::compare) gives for two TEXT values, without the values. `None`
    /// if the set has no collation of that name.
    pub fn compare_text(&self, name: &str, a: &str, b: &str) -> Option<Ordering> {
        Some(self.get(name)?.compare(a, b))
    }

    /// The end of `stem` in the collation named `name`, by its end function
    /// ([`with_stem_end`](Self::with_stem_end)): `Some(Some(end))`, a string above every
    /// string that begins with the stem; `Some(None)`, no string is above them all; and
    /// `None` if the set has no collation of that name, or it has no end function.
    pub fn stem_end(&self, name: &str, stem: &str) -> Option<Option<String>> {
        let stem_end = self.set.get(name)?.stem_end.as_ref()?;
        Some(stem_end(stem))
    }

    /// The prefix function of the collation named `name`, if it has one.
    pub(crate) fn prefix(&self, name: &str) -> Option<&PrefixFn> {
        self.set.get(name)?.prefix.as_ref()
    }

    /// The names, in byte order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.set.keys().map(String::as_str)
    }
}

/// The end of `stem` in the order of code points, which is [`Bytewise`]'s: the stem
/// with its last character stepped to the next code point, the surrogates passed over;
/// a last U+10FFFF, which has no next, dropped first and the one before it stepped.
/// `None` for a stem of nothing but U+10FFFF, the empty one included, since no string
/// is above every string that begins with it.
fn binary_stem_end(stem: &str) -> Option<String> {
    let mut end = stem.to_string();
    while let Some(last) = end.pop() {
        let next = match last {
            '\u{D7FF}' => Some('\u{E000}'),
            char::MAX => None,
            c => char::from_u32(u32::from(c) + 1),
        };
        if let Some(next) = next {
            end.push(next);
            return Some(end);
        }
    }
    None
}

/// The first 8 bytes, padded with zeros.
fn first_eight(bytes: impl Iterator<Item = u8>) -> [u8; 8] {
    let mut out = [0; 8];
    for (slot, b) in out.iter_mut().zip(bytes) {
        *slot = b;
    }
    out
}

impl Default for Collations {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Collations {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.set.keys()).finish()
    }
}
