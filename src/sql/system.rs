//! The system tables (`docs/sql-layer-plan.md`, section 8): the tables of the schema
//! `system`, whose rows the layer makes from the transaction's tree each time one is
//! read. Nothing is stored for one, and none can be written: the schema records of
//! `tables` are the one source. They show what the Rust API shows (live columns only,
//! no dropped ones, no fill values, no ids), as the transaction sees it, its own
//! uncommitted changes of schema included; a read of one is not guarded at the commit.
//!
//! The system tables list themselves: `system.tables` has a row for each of the four
//! and `system.columns` a row for each of their columns, made from the definitions
//! here, where each TEXT column has the collation `binary`. They have no indexes.
//!
//! The rows are in a stated order, this build's: by schema (the empty string, a
//! table of the partition's, before `system`), then by name in byte order, then by
//! position, or for indexes the order defined.
//!
//! **Adding a system table**: a variant, in [`SystemTable::ALL`] in the byte order of
//! the names; its name and its columns; a function from [`Schemas`] to its rows, in a
//! stated order (or from the transaction, if it shows something other than schemas);
//! its table in the client guide; its tests in `tests/system.rs`.

use super::names::SYSTEM;
use crate::model::tables::{Column, DEFAULT_COLLATION, Table, Type, Value};

/// A system table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SystemTable {
    /// `system.tables`: a row a table.
    Tables,
    /// `system.columns`: a row a live column.
    Columns,
    /// `system.indexes`: a row an index.
    Indexes,
    /// `system.index_columns`: a row a column of an index.
    IndexColumns,
}

/// What the rows of a system table are made from: every table's name in byte order,
/// and, for the tables that need them, every table's handle in that order.
#[derive(Debug, Default)]
pub(super) struct Schemas {
    pub(super) names: Vec<String>,
    /// Empty unless the read needs the schemas.
    pub(super) tables: Vec<Table>,
}

impl SystemTable {
    /// Every system table, in the byte order of their names.
    pub(super) const ALL: [SystemTable; 4] = [
        SystemTable::Columns,
        SystemTable::IndexColumns,
        SystemTable::Indexes,
        SystemTable::Tables,
    ];

    pub(super) fn name(self) -> &'static str {
        match self {
            SystemTable::Tables => "tables",
            SystemTable::Columns => "columns",
            SystemTable::Indexes => "indexes",
            SystemTable::IndexColumns => "index_columns",
        }
    }

    /// The columns, defined as a stored table's are.
    pub(super) fn columns(self) -> Vec<Column> {
        let text = |name: &str| {
            Column::new(name, Type::Text)
                .not_null()
                .collate(DEFAULT_COLLATION)
        };
        let integer = |name: &str| Column::new(name, Type::Integer).not_null();
        let boolean = |name: &str| Column::new(name, Type::Boolean).not_null();
        match self {
            SystemTable::Tables => vec![text("schema"), text("name")],
            SystemTable::Columns => vec![
                text("schema"),
                text("table_name"),
                integer("position"),
                text("name"),
                text("type"),
                boolean("nullable"),
                Column::new("collation", Type::Text).collate(DEFAULT_COLLATION),
            ],
            SystemTable::Indexes => vec![
                text("schema"),
                text("name"),
                text("table_name"),
                boolean("is_unique"),
                boolean("is_primary"),
                boolean("is_constraint"),
                boolean("has_prefix"),
            ],
            SystemTable::IndexColumns => vec![
                text("schema"),
                text("table_name"),
                text("index_name"),
                integer("position"),
                text("column_name"),
            ],
        }
    }

    /// Whether its rows need every table's schema: all but `system.tables`, which
    /// needs the names alone.
    pub(super) fn reads_schemas(self) -> bool {
        self != SystemTable::Tables
    }

    /// The rows, in the order the module gives.
    pub(super) fn rows(self, schemas: &Schemas) -> Vec<Vec<Value>> {
        match self {
            SystemTable::Tables => tables(schemas),
            SystemTable::Columns => columns(schemas),
            SystemTable::Indexes => indexes(schemas),
            SystemTable::IndexColumns => index_columns(schemas),
        }
    }
}

/// The schema of a table of the partition, as the column `schema` holds it.
const PARTITION: &str = "";

fn tables(schemas: &Schemas) -> Vec<Vec<Value>> {
    let own = schemas
        .names
        .iter()
        .map(|name| vec![Value::text(PARTITION), Value::text(name.as_str())]);
    let system = SystemTable::ALL
        .iter()
        .map(|t| vec![Value::text(SYSTEM), Value::text(t.name())]);
    own.chain(system).collect()
}

fn columns(schemas: &Schemas) -> Vec<Vec<Value>> {
    let mut rows = Vec::new();
    let mut add = |schema: &str, table: &str, columns: &[Column]| {
        for (i, column) in columns.iter().enumerate() {
            rows.push(vec![
                Value::text(schema),
                Value::text(table),
                Value::Integer(i as i64 + 1),
                Value::text(column.name()),
                Value::text(type_name(column.ty())),
                Value::Boolean(column.is_nullable()),
                column.collation().map_or(Value::Null, Value::text),
            ]);
        }
    };
    for table in &schemas.tables {
        add(PARTITION, table.name(), table.columns());
    }
    for table in SystemTable::ALL {
        add(SYSTEM, table.name(), &table.columns());
    }
    rows
}

fn indexes(schemas: &Schemas) -> Vec<Vec<Value>> {
    let mut rows = Vec::new();
    for table in &schemas.tables {
        for index in table.indexes() {
            rows.push(vec![
                Value::text(PARTITION),
                Value::text(index.name()),
                Value::text(table.name()),
                Value::Boolean(index.is_unique()),
                Value::Boolean(index.is_primary()),
                Value::Boolean(index.is_constraint()),
                Value::Boolean(index.has_prefix() == Some(true)),
            ]);
        }
    }
    rows
}

fn index_columns(schemas: &Schemas) -> Vec<Vec<Value>> {
    let mut rows = Vec::new();
    for table in &schemas.tables {
        for index in table.indexes() {
            for (i, column) in index.columns().iter().enumerate() {
                rows.push(vec![
                    Value::text(PARTITION),
                    Value::text(table.name()),
                    Value::text(index.name()),
                    Value::Integer(i as i64 + 1),
                    Value::text(column.as_str()),
                ]);
            }
        }
    }
    rows
}

/// A type's name, as SQL writes it.
pub(super) fn type_name(ty: Type) -> &'static str {
    match ty {
        Type::Integer => "INTEGER",
        Type::Real => "REAL",
        Type::Text => "TEXT",
        Type::Blob => "BLOB",
        Type::Boolean => "BOOLEAN",
    }
}
