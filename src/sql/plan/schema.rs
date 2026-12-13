//! Planning the schema statements (`docs/sql-layer-plan.md`, section 6, and
//! `docs/sql-alter-table-plan.md` for `ALTER TABLE`). Every refusal the planner can make
//! with a span it makes itself, before `tables` is called; what it cannot (a name too
//! long, too many columns, a row that does not fit) comes back from the call as
//! [`Error::Db`].

use sqlparse::Span;
use sqlparse::ast::{
    AlterAction, AlterTable, ColumnConstraintKind, ColumnDef, CreateIndex, CreateTable, DataType,
    DropIndex, DropTable, Expr, Ident, IndexedColumn, QualifiedName, SortOrder,
    TableConstraintKind,
};

use super::write::check_stored;
use super::{Alter, Cx, Node};
use crate::engine::Connector;
use crate::model::tables::{
    Column, DEFAULT_COLLATION, INLINE_MAX, Index, MAX_NAME, Table, Tx, Type, Value,
};
use crate::sql::expr::bind::{Binder, Place, check_supported};
use crate::sql::expr::eval::{Env, eval};
use crate::sql::names;
use crate::sql::params::Uses;
use crate::sql::{Error, NameError};

/// `CREATE TABLE [IF NOT EXISTS] name (column, ... [, constraint, ...])`. The
/// statement is checked whole first, so that `IF NOT EXISTS` gives
/// [`Node::Nothing`] exactly where the statement without it gives
/// [`NameError::TableExists`].
pub(super) fn create_table<C: Connector>(tx: &Tx<C>, create: &CreateTable) -> Result<Node, Error> {
    let ident = names::unqualified(&create.name)?;
    let mut columns: Vec<Column> = Vec::new();
    let mut keys: Vec<Key<'_>> = Vec::new();
    for def in &create.columns {
        if names::taken(&def.name.name, columns.iter().map(Column::name)) {
            return Err(Error::name(
                NameError::DuplicateColumn,
                &def.name.name,
                def.name.span,
            ));
        }
        let at = columns.len();
        let (column, _) = column(
            tx,
            def,
            For::Create {
                at,
                keys: &mut keys,
            },
        )?;
        columns.push(column);
    }
    for constraint in &create.constraints {
        let (primary, indexed) = match &constraint.kind {
            TableConstraintKind::PrimaryKey(indexed) => (true, indexed),
            TableConstraintKind::Unique(indexed) => (false, indexed),
            TableConstraintKind::Check(_) => return unsupported("CHECK", constraint.span),
            TableConstraintKind::ForeignKey { .. } => {
                return unsupported("FOREIGN KEY", constraint.span);
            }
        };
        let positions = key_columns(tx, indexed, &columns)?;
        add_key(
            &mut keys,
            Key {
                primary,
                name: constraint.name.as_ref(),
                columns: positions,
                span: constraint.span,
            },
        )?;
    }
    // A primary key's columns are not nullable.
    for key in keys.iter().filter(|k| k.primary) {
        for &at in &key.columns {
            columns[at] = columns[at].clone().not_null();
        }
    }
    if names::table_taken(tx, ident)? {
        if create.if_not_exists {
            return Ok(Node::Nothing);
        }
        return Err(Error::name(NameError::TableExists, &ident.name, ident.span));
    }
    let indexes = name_keys(tx, &ident.name, &columns, &keys)?;
    Ok(Node::CreateTable {
        name: ident.name.to_string(),
        columns,
        indexes,
    })
}

/// A key of `CREATE TABLE` being planned: a primary key or a unique key.
struct Key<'a> {
    primary: bool,
    /// The name given with `CONSTRAINT name`.
    name: Option<&'a Ident>,
    /// Its columns, by position in the statement, in the key's order.
    columns: Vec<usize>,
    /// The constraint's.
    span: Span,
}

/// The statement a column is planned for.
enum For<'k, 'a> {
    /// `CREATE TABLE`, whose `at`th column it is: a key it declares is added to `keys`,
    /// and a `DEFAULT` is `Unsupported`.
    Create {
        at: usize,
        keys: &'k mut Vec<Key<'a>>,
    },
    /// `ALTER TABLE ... ADD`: a key is `Unsupported`, and a `DEFAULT` is the fill value,
    /// settled by the function given, for the column as it stands.
    Add(&'k mut dyn FnMut(&Column, &Expr) -> Result<Value, Error>),
}

/// The column `def` with its constraints, each refused or taken in the order written, for
/// the statement `plan` says; and for `ALTER TABLE ... ADD` its fill value, `Value::Null`
/// for none (`docs/sql-alter-table-plan.md`, section 4).
fn column<'a, C: Connector>(
    tx: &Tx<C>,
    def: &'a ColumnDef,
    mut plan: For<'_, 'a>,
) -> Result<(Column, Value), Error> {
    let ty = type_of(def.data_type);
    let mut column = Column::new(&*def.name.name, ty);
    let mut collated = false;
    let mut fill: Option<Value> = None;
    for constraint in &def.constraints {
        let span = constraint.span;
        match &constraint.kind {
            // A name given to `NOT NULL`, `COLLATE` or `ADD`'s `DEFAULT` has nowhere to
            // be kept.
            ColumnConstraintKind::NotNull => column = column.not_null(),
            ColumnConstraintKind::Collate(name) => {
                if ty != Type::Text {
                    return Err(Error::Invalid {
                        what: "a COLLATE on a column that is not TEXT",
                        span,
                    });
                }
                if collated {
                    return Err(Error::Invalid {
                        what: "a second COLLATE on a column",
                        span,
                    });
                }
                collated = true;
                column = column.collate(names::collation(tx, name)?);
            }
            ColumnConstraintKind::PrimaryKey | ColumnConstraintKind::Unique => match &mut plan {
                For::Create { at, keys } => add_key(
                    keys,
                    Key {
                        primary: constraint.kind == ColumnConstraintKind::PrimaryKey,
                        name: constraint.name.as_ref(),
                        columns: vec![*at],
                        span,
                    },
                )?,
                For::Add(_) => {
                    return unsupported("a PRIMARY KEY or UNIQUE column added to a table", span);
                }
            },
            ColumnConstraintKind::Check(_) => return unsupported("CHECK", span),
            ColumnConstraintKind::Default(expr) => match &mut plan {
                For::Create { .. } => return unsupported("DEFAULT", span),
                For::Add(settle) => {
                    // Refused before its expression is walked, as a second `COLLATE` is
                    // before its collation is looked up.
                    if fill.is_some() {
                        return Err(Error::Invalid {
                            what: "a second DEFAULT on a column",
                            span,
                        });
                    }
                    fill = Some(settle(&column, expr)?);
                }
            },
            ColumnConstraintKind::References(_) => return unsupported("REFERENCES", span),
        }
    }
    Ok((column, fill.unwrap_or(Value::Null)))
}

/// Adds `key`, refusing a second primary key.
fn add_key<'a>(keys: &mut Vec<Key<'a>>, key: Key<'a>) -> Result<(), Error> {
    if key.primary && keys.iter().any(|k| k.primary) {
        return Err(Error::Invalid {
            what: "a second primary key",
            span: key.span,
        });
    }
    keys.push(key);
    Ok(())
}

/// The positions of a table constraint's columns among `columns`, each found by the
/// rule of names.
fn key_columns<C: Connector>(
    tx: &Tx<C>,
    indexed: &[IndexedColumn],
    columns: &[Column],
) -> Result<Vec<usize>, Error> {
    let mut positions = Vec::new();
    for column in indexed {
        let Some(name) = names::find(&column.name, columns.iter().map(Column::name))? else {
            return Err(Error::name(
                NameError::NoColumn,
                &column.name.name,
                column.name.span,
            ));
        };
        let at = columns
            .iter()
            .position(|c| c.name() == name)
            .expect("found among them");
        if positions.contains(&at) {
            return Err(Error::Invalid {
                what: "a key or an index that names a column twice",
                span: column.name.span,
            });
        }
        check_indexed_column(tx, column, &columns[at])?;
        positions.push(at);
    }
    Ok(positions)
}

/// The `COLLATE` and direction of a column of a key or an index: a `COLLATE` must
/// name the column's own collation (`binary` for a column with none), and `DESC` is
/// refused.
pub(super) fn check_indexed_column<C: Connector>(
    tx: &Tx<C>,
    indexed: &IndexedColumn,
    column: &Column,
) -> Result<(), Error> {
    if let Some(collation) = &indexed.collation {
        let name = names::collation(tx, collation)?;
        if name != column.collation().unwrap_or(DEFAULT_COLLATION) {
            return unsupported("a COLLATE other than the column's", collation.span);
        }
    }
    if indexed.order == SortOrder::Desc {
        return unsupported("DESC", indexed.name.span);
    }
    Ok(())
}

/// The keys as `tables` indexes, each named: a name given with `CONSTRAINT` must be
/// new in the database and the statement; a key with none gets one invented,
/// `<table>_pkey` or `<table>_<columns>_key`, numbered `_2`, `_3` and on past a name
/// taken (PostgreSQL's scheme).
fn name_keys<C: Connector>(
    tx: &Tx<C>,
    table: &str,
    columns: &[Column],
    keys: &[Key<'_>],
) -> Result<Vec<Index>, Error> {
    let stored = names::index_names(tx)?;
    let mut used: Vec<String> = Vec::new();
    let taken = |name: &str, used: &[String]| {
        names::taken(name, stored.iter().chain(used).map(String::as_str))
    };
    for name in keys.iter().filter_map(|k| k.name) {
        if taken(&name.name, &used) {
            return Err(Error::name(NameError::IndexExists, &name.name, name.span));
        }
        used.push(name.name.to_string());
    }
    let mut indexes = Vec::new();
    for key in keys {
        let names: Vec<&str> = key.columns.iter().map(|&at| columns[at].name()).collect();
        let name = match key.name {
            Some(name) => name.name.to_string(),
            None => {
                let base = if key.primary {
                    format!("{table}_pkey")
                } else {
                    format!("{table}_{}_key", names.join("_"))
                };
                let mut name = base.clone();
                let mut n = 2;
                while taken(&name, &used) {
                    name = format!("{base}_{n}");
                    n += 1;
                }
                if name.len() > MAX_NAME {
                    return Err(Error::Invalid {
                        what: "an invented index name over 255 bytes: name the key with CONSTRAINT",
                        span: key.span,
                    });
                }
                used.push(name.clone());
                name
            }
        };
        indexes.push(if key.primary {
            Index::primary(name, &names)
        } else {
            Index::unique_key(name, &names)
        });
    }
    Ok(indexes)
}

/// `CREATE [UNIQUE] INDEX [IF NOT EXISTS] name ON table (column, ...)`. The statement
/// is checked whole first, so that `IF NOT EXISTS` gives [`Node::Nothing`] exactly
/// where the statement without it gives [`NameError::IndexExists`]: a name any index of
/// the database has, without regard to ASCII case. `UNIQUE` makes an index unique, not
/// a constraint's.
pub(super) fn create_index<C: Connector>(tx: &Tx<C>, create: &CreateIndex) -> Result<Node, Error> {
    let name = names::unqualified(&create.name)?;
    let on = names::unqualified(&create.table)?;
    let Some(table) = names::table(tx, on)? else {
        return Err(Error::name(NameError::NoTable, &on.name, on.span));
    };
    let positions = key_columns(tx, &create.columns, table.columns())?;
    if let Some(selection) = &create.selection {
        return unsupported("WHERE", selection.span);
    }
    if names::taken(
        &name.name,
        names::index_names(tx)?.iter().map(String::as_str),
    ) {
        if create.if_not_exists {
            return Ok(Node::Nothing);
        }
        return Err(Error::name(NameError::IndexExists, &name.name, name.span));
    }
    let columns: Vec<&str> = positions
        .iter()
        .map(|&at| table.columns()[at].name())
        .collect();
    let index = Index::new(&*name.name, &columns);
    let index = if create.unique { index.unique() } else { index };
    Ok(Node::CreateIndex { table, index })
}

/// `DROP INDEX [IF EXISTS] name`, found in the record of index names by the rule. The
/// index of a key constraint, a primary key's or a `UNIQUE` of `CREATE TABLE`'s, is
/// refused, with `IF EXISTS` or without: nothing in the dialect drops a constraint,
/// short of dropping its table.
pub(super) fn drop_index<C: Connector>(tx: &Tx<C>, drop: &DropIndex) -> Result<Node, Error> {
    let ident = names::unqualified(&drop.name)?;
    let Some((table, name)) = names::index(tx, ident)? else {
        if drop.if_exists {
            return Ok(Node::Nothing);
        }
        return Err(Error::name(NameError::NoIndex, &ident.name, ident.span));
    };
    let constraint = table
        .indexes()
        .any(|index| index.name() == name && index.is_constraint());
    if constraint {
        return Err(Error::Invalid {
            what: "the index of a PRIMARY KEY or UNIQUE constraint is dropped only with its table",
            span: ident.span,
        });
    }
    Ok(Node::DropIndex { table, index: name })
}

/// `ALTER TABLE name ADD [COLUMN] column` or `ALTER TABLE name DROP [COLUMN] column`
/// (`docs/sql-alter-table-plan.md`): the table found as `CREATE INDEX` finds its own, then
/// the action's parts refused in the order written (section 6). Either `RENAME` is
/// refused whole, before any name is looked up: `tables` has no call behind it.
pub(super) fn alter_table<C: Connector>(
    cx: &Cx<'_, C>,
    alter: &AlterTable,
    uses: &mut Uses,
) -> Result<Node, Error> {
    if let AlterAction::RenameTable(_) | AlterAction::RenameColumn { .. } = alter.action {
        return Err(Error::Unsupported {
            what: "ALTER TABLE ... RENAME",
            span: None,
        });
    }
    let ident = names::unqualified(&alter.name)?;
    let Some(table) = names::table(cx.tx, ident)? else {
        return Err(Error::name(NameError::NoTable, &ident.name, ident.span));
    };
    let action = match &alter.action {
        AlterAction::AddColumn(def) => add_column(cx, &table, def, uses)?,
        AlterAction::DropColumn(name) => drop_column(&table, name)?,
        AlterAction::RenameTable(_) | AlterAction::RenameColumn { .. } => {
            unreachable!("refused above")
        }
    };
    Ok(Node::AlterTable(Box::new(super::AlterTable {
        table,
        action,
    })))
}

/// `ADD [COLUMN] def` to `table` (section 4): its name new among the live columns by the
/// rule of names, its constraints as `CREATE TABLE`'s are taken but a key, which is
/// `Unsupported`, and a `DEFAULT`, the fill value; then, every constraint read, a NOT
/// NULL column refused with no fill or a NULL one, whatever the rows, since a row another
/// transaction writes meanwhile reads the fill.
fn add_column<C: Connector>(
    cx: &Cx<'_, C>,
    table: &Table,
    def: &ColumnDef,
    uses: &mut Uses,
) -> Result<Alter, Error> {
    if names::taken(&def.name.name, table.columns().iter().map(Column::name)) {
        return Err(Error::name(
            NameError::DuplicateColumn,
            &def.name.name,
            def.name.span,
        ));
    }
    let mut settle = |column: &Column, expr: &Expr| fill(cx, uses, column, expr);
    let (column, fill) = column(cx.tx, def, For::Add(&mut settle))?;
    if !column.is_nullable() && fill == Value::Null {
        return Err(Error::Invalid {
            what: "a NOT NULL column added with no DEFAULT, or a NULL one",
            span: def.name.span,
        });
    }
    Ok(Alter::Add { column, fill })
}

/// The fill value a `DEFAULT` gives `column` (section 4.1), settled now as a `LIMIT` is:
/// its forms through the walk (a subquery, a parameter and an aggregate refused), bound
/// with no sources (a bare column is [`NameError::NoColumn`], a qualified one
/// [`NameError::NoTable`]), of the column's type or an
/// untyped NULL, evaluated (its error, if it fails), and a TEXT or a BLOB of at most 255
/// bytes, the longest `tables` keeps. Not inlined: the binder and the evaluator recurse
/// below it.
#[inline(never)]
fn fill<C: Connector>(
    cx: &Cx<'_, C>,
    uses: &mut Uses,
    column: &Column,
    expr: &Expr,
) -> Result<Value, Error> {
    check_supported(expr, Place::Default)?;
    let collations = cx.tx.db().collations();
    let mut binder = Binder::joined(collations, &[], Vec::new(), cx.params, uses, cx);
    let typed = binder.bind(expr).map_err(|e| *e)?;
    check_stored(column, typed.ty, expr.span)?;
    let value = eval(&typed.bound, &[], &Env::plain(collations))
        .map_err(|e| *e)?
        .into_owned();
    let length = match &value {
        Value::Text(text) => text.len(),
        Value::Blob(bytes) => bytes.len(),
        _ => 0,
    };
    if length > INLINE_MAX {
        return Err(Error::Invalid {
            what: "a DEFAULT over 255 bytes",
            span: expr.span,
        });
    }
    Ok(value)
}

/// `DROP [COLUMN] name` of `table` (section 5): a live column by the rule of names; not
/// one an index names (a constraint's index asked first, since nothing in the dialect
/// drops a constraint), nor the table's last column.
fn drop_column(table: &Table, name: &Ident) -> Result<Alter, Error> {
    let at = names::column(table.columns(), name)?;
    let column = table.columns()[at].name();
    let names_it = |index: &Index| index.columns().iter().any(|c| c == column);
    let what = if table.indexes().any(|i| i.is_constraint() && names_it(i)) {
        Some("a column of a PRIMARY KEY or UNIQUE constraint is dropped only with its table")
    } else if table.indexes().any(names_it) {
        Some("a column an index names: drop the index first")
    } else if table.columns().len() == 1 {
        Some("the last column of a table")
    } else {
        None
    };
    if let Some(what) = what {
        return Err(Error::Invalid {
            what,
            span: name.span,
        });
    }
    Ok(Alter::Drop {
        column: column.to_string(),
    })
}

/// `DROP TABLE [IF EXISTS] name`.
pub(super) fn drop_table<C: Connector>(tx: &Tx<C>, drop: &DropTable) -> Result<Node, Error> {
    let ident = names::unqualified(&drop.name)?;
    match names::table(tx, ident)? {
        Some(table) => Ok(Node::DropTable {
            name: table.name().to_string(),
        }),
        None if drop.if_exists => Ok(Node::Nothing),
        None => Err(Error::name(NameError::NoTable, &ident.name, ident.span)),
    }
}

/// `ANALYZE [name]` (`docs/sql-statistics-plan.md`, section 6): the table `name` finds by
/// the rule of names ([`NameError::NoTable`]), or with none every table of the partition
/// in the order of their names, none an error. A system table is `Invalid`, as a write
/// to one is, after the qualifier and the name are found as a read finds them.
pub(super) fn analyze<C: Connector>(
    tx: &Tx<C>,
    name: Option<&QualifiedName>,
) -> Result<Node, Error> {
    let Some(name) = name else {
        let tables = names::every_table(tx)?;
        return Ok(Node::Analyze { tables });
    };
    if let Some(schema) = &name.schema {
        names::system_table(schema, &name.name)?;
        return Err(Error::Invalid {
            what: "ANALYZE of a system table",
            span: Span::new(schema.span.start, name.name.span.end),
        });
    }
    let ident = &name.name;
    match names::table(tx, ident)? {
        Some(table) => Ok(Node::Analyze {
            tables: vec![table],
        }),
        None => Err(Error::name(NameError::NoTable, &ident.name, ident.span)),
    }
}

/// The table model's type of a column of `type`.
fn type_of(ty: DataType) -> Type {
    match ty {
        DataType::Integer => Type::Integer,
        DataType::Real => Type::Real,
        DataType::Text => Type::Text,
        DataType::Blob => Type::Blob,
        DataType::Boolean => Type::Boolean,
    }
}

/// A part of a statement the layer does not run, at `span`.
fn unsupported<T>(what: &'static str, span: Span) -> Result<T, Error> {
    Err(Error::Unsupported {
        what,
        span: Some(span),
    })
}
