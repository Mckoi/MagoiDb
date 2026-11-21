//! Table definitions, the schema's encoding, and the set of collations.
//!
//! **A schema** is one record a table, at its schema key, read whole:
//!
//! ```text
//! schema = [layout u8][next column id u16][next index id u16][name]
//!          [column count u16][column]* [index count u16][index]*
//! column = [id u16][type u8][nullable u8][name][collation]
//! index  = [id u16][flags u8][name][column count u8][column id u16]*
//! name   = [length u8][UTF-8 bytes]
//! ```
//!
//! The numbers are big-endian. A collation is a name as a table's name is, empty for a
//! column that is not TEXT. Types are 0 INTEGER, 1 REAL, 2 TEXT, 3 BLOB, 4 BOOLEAN;
//! layouts are 0 for rows. An index's flags are 1 unique, 2 primary and 4 a prefix in
//! each slot, and its columns are named by id, in the index's order.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use super::store::{Layout, Shape};
use super::value::{Cell, ROW_ID_BYTES, VERSION_BYTES, encode_body, escaped_len};
use super::{Error, MAX_ROW, Type, Value};
use crate::collections::{AsciiCaseInsensitive, Bytewise, Collation};

/// The longest name of a table, a column, an index or a collation, in bytes.
pub const MAX_NAME: usize = 255;

/// The collation a TEXT column has unless it names another.
pub const DEFAULT_COLLATION: &str = "binary";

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
/// unique or the table's primary key, and its slots' form.
///
/// A slot holds a row id, and in some indexes a prefix of the value of the index's
/// first column before it, which settles most comparisons without reading the row. An
/// index whose first column is INTEGER, REAL or BOOLEAN has the prefix unless
/// [`without_prefix`](Self::without_prefix) refuses it; one on TEXT or BLOB has it only
/// if [`with_prefix`](Self::with_prefix) asks, and for TEXT only if the column's
/// collation can make one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Index {
    name: String,
    columns: Vec<String>,
    unique: bool,
    primary: bool,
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
            prefix: None,
        }
    }

    /// The table's primary key: unique, on columns that are not nullable. A table has
    /// at most one.
    pub fn primary(name: impl Into<String>, columns: &[&str]) -> Self {
        Self {
            unique: true,
            primary: true,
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

    /// Whether the slots hold a prefix: for an index of a stored table, always known;
    /// for one being defined, `None` until the table is created, unless it said.
    pub fn has_prefix(&self) -> Option<bool> {
        self.prefix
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
    /// Its columns' positions in the table, in the index's order.
    pub(crate) positions: Vec<usize>,
}

impl StoredIndex {
    pub(crate) fn prefixed(&self) -> bool {
        self.def.prefix == Some(true)
    }
}

/// A table's schema as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Schema {
    pub(crate) name: String,
    pub(crate) layout: Layout,
    pub(crate) next_column: u16,
    pub(crate) next_index: u16,
    /// The columns' ids, in column order.
    pub(crate) ids: Vec<u16>,
    /// The columns, in column order, a TEXT column's collation filled in.
    pub(crate) columns: Vec<Column>,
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
        // A row of NULLs must fit: the row id, the version and the null bits, each byte
        // of which may take two once escaped.
        if ROW_ID_BYTES + VERSION_BYTES + 2 * def.columns.len().div_ceil(8) > MAX_ROW {
            return Err(Error::BadDefinition("too many columns for a row to fit"));
        }
        let mut columns = Vec::with_capacity(def.columns.len());
        for (i, column) in def.columns.iter().enumerate() {
            check_name(&column.name, "a column's name is 1 to 255 bytes")?;
            if def.columns[..i].iter().any(|c| c.name == column.name) {
                return Err(Error::DuplicateColumn(column.name.clone()));
            }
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
            columns.push(column);
        }
        let n = u16::try_from(columns.len()).expect("checked against the row's length");
        // The smallest row the columns can hold must fit too: NULL where a column allows
        // it, otherwise the shortest value of its type.
        let smallest: Vec<Cell> = columns
            .iter()
            .map(|c| {
                Cell::Value(match (c.nullable, c.ty) {
                    (true, _) => Value::Null,
                    (false, Type::Integer) => Value::Integer(0),
                    (false, Type::Real) => Value::Real(0.0),
                    (false, Type::Boolean) => Value::Boolean(false),
                    (false, Type::Text) => Value::Text(String::new()),
                    (false, Type::Blob) => Value::Blob(Vec::new()),
                })
            })
            .collect();
        let types: Vec<Type> = columns.iter().map(|c| c.ty).collect();
        let ids: Vec<u16> = (1..=n).collect();
        let body = encode_body(1, &smallest, &types, &ids)?;
        if ROW_ID_BYTES + escaped_len(&body) > MAX_ROW {
            return Err(Error::BadDefinition(
                "the smallest row of these columns does not fit",
            ));
        }
        let mut schema = Self {
            name: def.name.to_string(),
            layout: Layout::Rows,
            next_column: n + 1,
            next_index: 1,
            ids,
            columns,
            indexes: Vec::new(),
        };
        if def.indexes.len() >= usize::from(u16::MAX) {
            return Err(Error::BadDefinition("too many indexes"));
        }
        for index in def.indexes {
            schema.add_index(index, collations)?;
        }
        Ok(schema)
    }

    /// Adds an index to a schema being defined, with the next index id.
    fn add_index(&mut self, index: &Index, collations: &Collations) -> Result<(), Error> {
        check_name(&index.name, "an index's name is 1 to 255 bytes")?;
        if self.indexes.iter().any(|i| i.def.name == index.name) {
            return Err(Error::BadDefinition("two indexes of one name"));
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
            if index.primary && self.columns[position].nullable {
                return Err(Error::BadDefinition(
                    "a primary key's columns are not nullable",
                ));
            }
            positions.push(position);
        }
        if index.primary && self.indexes.iter().any(|i| i.def.primary) {
            return Err(Error::BadDefinition("a table has at most one primary key"));
        }
        let first = &self.columns[positions[0]];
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
        self.indexes.push(StoredIndex {
            id: self.next_index,
            def,
            positions,
        });
        self.next_index += 1;
        Ok(())
    }

    /// What the store needs of the table `table`.
    pub(crate) fn shape(&self, table: u32) -> Shape {
        let columns: Vec<(u16, Type)> = self
            .ids
            .iter()
            .zip(&self.columns)
            .map(|(&id, c)| (id, c.ty))
            .collect();
        Shape::new(table, self.layout, &columns)
    }

    /// The position of the column named `name`.
    pub(crate) fn position(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name == name)
    }

    /// The index named `name`.
    pub(crate) fn index(&self, name: &str) -> Option<&StoredIndex> {
        self.indexes.iter().find(|i| i.def.name == name)
    }

    /// Refuses a value of another type than its column's, or a NULL in a column that
    /// is not nullable.
    pub(crate) fn check_value(&self, position: usize, value: &Value) -> Result<(), Error> {
        let column = &self.columns[position];
        match value.type_of() {
            None if !column.nullable => Err(Error::NotNull(column.name.clone())),
            Some(ty) if ty != column.ty => Err(Error::WrongValue {
                column: self.ids[position],
                expected: column.ty,
            }),
            _ => Ok(()),
        }
    }

    /// Refuses a whole row: the number of values, then each as
    /// [`check_value`](Self::check_value) does.
    pub(crate) fn check_row(&self, values: &[Value]) -> Result<(), Error> {
        if values.len() != self.columns.len() {
            return Err(Error::ColumnCount {
                given: values.len(),
                expected: self.columns.len(),
            });
        }
        for (i, value) in values.iter().enumerate() {
            self.check_value(i, value)?;
        }
        Ok(())
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = vec![self.layout.code()];
        out.extend_from_slice(&self.next_column.to_be_bytes());
        out.extend_from_slice(&self.next_index.to_be_bytes());
        put_name(&self.name, &mut out);
        let n = u16::try_from(self.columns.len()).expect("at most u16::MAX columns");
        out.extend_from_slice(&n.to_be_bytes());
        for (&id, column) in self.ids.iter().zip(&self.columns) {
            out.extend_from_slice(&id.to_be_bytes());
            out.push(type_code(column.ty));
            out.push(u8::from(column.nullable));
            put_name(&column.name, &mut out);
            put_name(column.collation.as_deref().unwrap_or(""), &mut out);
        }
        let n = u16::try_from(self.indexes.len()).expect("at most u16::MAX indexes");
        out.extend_from_slice(&n.to_be_bytes());
        for index in &self.indexes {
            out.extend_from_slice(&index.id.to_be_bytes());
            out.push(
                u8::from(index.def.unique)
                    | u8::from(index.def.primary) << 1
                    | u8::from(index.prefixed()) << 2,
            );
            put_name(&index.def.name, &mut out);
            out.push(u8::try_from(index.positions.len()).expect("checked"));
            for &position in &index.positions {
                out.extend_from_slice(&self.ids[position].to_be_bytes());
            }
        }
        out
    }

    /// The schema `bytes` hold: `None` if they do not read as one, or have bytes left
    /// over.
    pub(crate) fn decode(bytes: &[u8]) -> Option<Self> {
        let mut r = bytes;
        let layout = Layout::from_code(take_u8(&mut r)?)?;
        let next_column = take_u16(&mut r)?;
        let next_index = take_u16(&mut r)?;
        let name = take_name(&mut r)?;
        let n = take_u16(&mut r)?;
        let mut ids = Vec::new();
        let mut columns = Vec::new();
        for _ in 0..n {
            ids.push(take_u16(&mut r)?);
            let ty = type_from_code(take_u8(&mut r)?)?;
            let nullable = match take_u8(&mut r)? {
                0 => false,
                1 => true,
                _ => return None,
            };
            let name = take_name(&mut r)?;
            let collation = take_name(&mut r)?;
            let collation = match (ty, collation.is_empty()) {
                (Type::Text, false) => Some(collation),
                (_, true) if ty != Type::Text => None,
                _ => return None,
            };
            columns.push(Column {
                name,
                ty,
                nullable,
                collation,
            });
        }
        let n = take_u16(&mut r)?;
        let mut indexes = Vec::new();
        for _ in 0..n {
            let id = take_u16(&mut r)?;
            let flags = take_u8(&mut r)?;
            if flags >> 3 != 0 {
                return None;
            }
            let name = take_name(&mut r)?;
            let count = take_u8(&mut r)?;
            let mut positions = Vec::new();
            let mut names = Vec::new();
            for _ in 0..count {
                let column = take_u16(&mut r)?;
                let position = ids.iter().position(|&id| id == column)?;
                positions.push(position);
                names.push(columns[position].name.clone());
            }
            if positions.is_empty() {
                return None;
            }
            indexes.push(StoredIndex {
                id,
                def: Index {
                    name,
                    columns: names,
                    unique: flags & 1 != 0,
                    primary: flags & 2 != 0,
                    prefix: Some(flags & 4 != 0),
                },
                positions,
            });
        }
        r.is_empty().then_some(Self {
            name,
            layout,
            next_column,
            next_index,
            ids,
            columns,
            indexes,
        })
    }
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

#[derive(Clone)]
struct Entry {
    order: Order,
    prefix: Option<PrefixFn>,
}

/// The collations a handle and a merge function know, by name: `"binary"`
/// ([`Bytewise`]) and `"nocase"` ([`AsciiCaseInsensitive`]) to begin with, each with a
/// prefix function, and any the application adds. A schema stores a collation's name,
/// and the code is found here, so the clients and the partition servers must have the
/// same set ([`register_with`](super::register_with)). A collation's order, and its
/// prefix function, must never change once an index uses it: nothing can check it.
#[derive(Clone)]
pub struct Collations {
    set: BTreeMap<String, Entry>,
}

impl Collations {
    /// The two collations of the library. `"binary"`'s prefix is a string's first 8
    /// bytes, and `"nocase"`'s the first 8 with ASCII letters in lower case, each
    /// padded with zeros.
    pub fn new() -> Self {
        Self {
            set: BTreeMap::new(),
        }
        .with_prefix("binary", Bytewise, |s: &str| first_eight(s.bytes()))
        .with_prefix("nocase", AsciiCaseInsensitive, |s: &str| {
            first_eight(s.bytes().map(|b| b.to_ascii_lowercase()))
        })
    }

    /// The same set with `collation` under `name`, with no prefix function, in place of
    /// any there: an index on a TEXT column of this collation cannot ask for a prefix.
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
            },
        );
        self
    }

    /// The same set with `collation` under `name`, and `prefix`, its prefix function,
    /// in place of any there. If `prefix(a)` is below `prefix(b)` as bytes, `a` must be
    /// below `b` in the collation's order; all zeros is always a correct prefix.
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
            },
        );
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

    /// The prefix function of the collation named `name`, if it has one.
    pub(crate) fn prefix(&self, name: &str) -> Option<&PrefixFn> {
        self.set.get(name)?.prefix.as_ref()
    }

    /// The names, in byte order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.set.keys().map(String::as_str)
    }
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
