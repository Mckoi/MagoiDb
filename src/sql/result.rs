//! What a statement returns.

use crate::model::tables::{Type, Value};

/// A statement's result, owned: it borrows nothing from the transaction, so the
/// caller can commit with it in hand. A schema statement gives no columns, no rows and
/// 0 rows changed, whether or not it did anything; a query gives its columns' names
/// and types, and its rows, and changes 0 rows; a write gives no columns and no rows,
/// and the rows it inserted, updated or deleted.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ResultSet {
    columns: Vec<String>,
    types: Vec<Option<Type>>,
    rows: Vec<Vec<Value>>,
    rows_changed: u64,
}

impl ResultSet {
    /// A result of no columns and no rows.
    pub(super) fn empty() -> Self {
        Self::default()
    }

    /// A result of `columns`, named in order and of `types`, and `rows`, each a value
    /// for each column.
    pub(super) fn of(
        columns: Vec<String>,
        types: Vec<Option<Type>>,
        rows: Vec<Vec<Value>>,
    ) -> Self {
        debug_assert_eq!(columns.len(), types.len());
        debug_assert!(rows.iter().all(|row| row.len() == columns.len()));
        Self {
            columns,
            types,
            rows,
            rows_changed: 0,
        }
    }

    /// A write's result: no columns, no rows, and `n` rows changed.
    pub(super) fn changed(n: u64) -> Self {
        Self {
            rows_changed: n,
            ..Self::default()
        }
    }

    /// The rows, taken.
    pub(super) fn into_rows(self) -> Vec<Vec<Value>> {
        self.rows
    }

    /// The names of the result's columns, in order. A column of the table is named by
    /// its stored name, an item with `AS` by its alias as written, and any other
    /// expression by its text in the statement. Two columns can have one name.
    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    /// The types of the result's columns, in order: `None` for an expression with no
    /// type (`SELECT NULL FROM t`). A value in a column is of its type, or NULL.
    pub fn types(&self) -> &[Option<Type>] {
        &self.types
    }

    /// The rows, each a value for each column.
    pub fn rows(&self) -> &[Vec<Value>] {
        &self.rows
    }

    /// How many rows there are.
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// How many rows of a table the statement changed: for an `INSERT` the rows
    /// inserted; for an `UPDATE` the rows its `WHERE` kept, each written whether or not
    /// its values differ; for a `DELETE` the rows deleted. 0 for any other statement.
    pub fn rows_changed(&self) -> u64 {
        self.rows_changed
    }
}
