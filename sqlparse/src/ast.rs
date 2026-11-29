//! The syntax tree produced by [`parse`](crate::parse).
//!
//! These types are the crate's public contract with the SQL layer: the query
//! planner, and what runs the other statements against the table model.

use crate::Span;

/// One statement: a query, a data statement (`INSERT`, `UPDATE`, `DELETE`),
/// a statement that changes a schema, `ANALYZE`, or the end of a transaction;
/// or any of them but `ANALYZE` after `EXPLAIN`.
///
/// No statement holds another but `EXPLAIN`, which holds the statement it
/// explains; two hold a query: an `INSERT` whose rows come from one, and
/// `CREATE VIEW`.
#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    /// Boxed: a `Query` is larger than any other statement.
    Query(Box<Query>),
    Insert(Insert),
    Update(Update),
    Delete(Delete),
    CreateTable(CreateTable),
    DropTable(DropTable),
    AlterTable(AlterTable),
    CreateIndex(CreateIndex),
    DropIndex(DropIndex),
    CreateView(CreateView),
    DropView(DropView),
    /// `COMMIT`, the bare word.
    Commit,
    /// `ROLLBACK`, the bare word. No statement opens a transaction: when
    /// one starts is the SQL layer's.
    Rollback,
    /// `ANALYZE [table]`: the table named, or with none every table.
    /// `ANALYZE` is a contextual word, the word only as a statement's first
    /// token, written bare. Nothing follows the name, and `EXPLAIN ANALYZE`
    /// does not parse.
    Analyze(Option<QualifiedName>),
    /// `EXPLAIN [ESTIMATE] statement`: `EXPLAIN` is a contextual word, the
    /// word only as a statement's first token, written bare, and `ESTIMATE`
    /// one only right after it; `estimate` is set where it was written. It
    /// holds any statement but another `EXPLAIN`, which does not parse. The
    /// statement is boxed, so that `Statement` keeps its size.
    Explain {
        estimate: bool,
        statement: Box<Statement>,
    },
}

/// `INSERT INTO table [(column, ...)] (VALUES row, ... | query)`
///
/// Nothing is checked across the statement: a column named twice, rows of
/// different lengths and a row longer than the column list all parse.
#[derive(Debug, Clone, PartialEq)]
pub struct Insert {
    pub table: QualifiedName,
    /// Empty when no list is written. A written list has at least one name.
    pub columns: Vec<Ident>,
    pub source: InsertSource,
}

/// Where the rows of an `INSERT` come from.
#[derive(Debug, Clone, PartialEq)]
pub enum InsertSource {
    /// `VALUES (expr, ...), ...`: at least one row, each of at least one
    /// value. The rows need not be of one length. `VALUES` belongs to
    /// `INSERT` alone: it is not a query.
    Values(Vec<Vec<Expr>>),
    /// A whole query, which may be a `UNION` and have its own `ORDER BY` and
    /// `LIMIT`.
    Query(Box<Query>),
}

/// `UPDATE table SET column = expr, ... [WHERE selection]
/// [[ORDER BY order_by] LIMIT limit]`. The table takes no alias.
#[derive(Debug, Clone, PartialEq)]
pub struct Update {
    pub table: QualifiedName,
    /// At least one, in source order. A column may be set twice.
    pub assignments: Vec<Assignment>,
    pub selection: Option<Expr>,
    /// Empty unless `limit` is `Some`: an `ORDER BY` needs a `LIMIT`.
    pub order_by: Vec<OrderByItem>,
    pub limit: Option<Limit>,
}

/// `column = value` or `(column, ...) = value`: one assignment of an `UPDATE`'s
/// `SET`. A column takes no qualifier. The parser does not check what the value
/// of several columns is: `SET (a, b) = 1` parses, and the SQL layer refuses it.
#[derive(Debug, Clone, PartialEq)]
pub struct Assignment {
    /// One name for `a = value`; the names of `(a, b, ...) = value`, in source
    /// order. `(a) = value` is `a = value`.
    pub columns: Vec<Ident>,
    pub value: Expr,
}

/// `DELETE FROM table [WHERE selection] [[ORDER BY order_by] LIMIT limit]`.
/// The table takes no alias.
#[derive(Debug, Clone, PartialEq)]
pub struct Delete {
    pub table: QualifiedName,
    pub selection: Option<Expr>,
    /// Empty unless `limit` is `Some`: an `ORDER BY` needs a `LIMIT`.
    pub order_by: Vec<OrderByItem>,
    pub limit: Option<Limit>,
}

/// `CREATE VIEW [IF NOT EXISTS] name [(column, ...)] AS query`. The length
/// of the column list is not checked against the query.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateView {
    pub if_not_exists: bool,
    pub name: QualifiedName,
    /// Empty when no list is written. A written list has at least one name.
    pub columns: Vec<Ident>,
    pub query: Box<Query>,
}

/// `DROP VIEW [IF EXISTS] name`
#[derive(Debug, Clone, PartialEq)]
pub struct DropView {
    pub if_exists: bool,
    pub name: QualifiedName,
}

/// `[schema.]name`: the name of a table, a view or an index, wherever a
/// statement names one. The parser keeps the schema as written and gives it
/// no meaning.
///
/// Two names take no qualifier: the new name after `RENAME TO`, and the
/// table before a column or a `*` in an expression (`t.c`, `t.*`), where a
/// table read as `FROM s.t` is named `t`, or by its alias.
#[derive(Debug, Clone, PartialEq)]
pub struct QualifiedName {
    /// Boxed, so that the usual name, with no schema, spends 8 bytes on it
    /// and not 40: a `TableRef` holds one, and is on the parser's stack at
    /// every level of a subquery in `FROM`. Unboxed, the deepest of those
    /// overflowed a 448 KiB stack.
    pub schema: Option<Box<Ident>>,
    pub name: Ident,
}

/// `CREATE TABLE [IF NOT EXISTS] name (column, ... [, table_constraint, ...])`
///
/// Nothing is checked across the statement: two columns of one name, two
/// primary keys or a constraint naming a column that is not there all parse.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateTable {
    pub if_not_exists: bool,
    pub name: QualifiedName,
    /// At least one. Every column comes before every table constraint.
    pub columns: Vec<ColumnDef>,
    /// In source order. Empty when there is none.
    pub constraints: Vec<TableConstraint>,
}

/// `name type constraint*`: one column of `CREATE TABLE` or of
/// `ALTER TABLE ... ADD`.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDef {
    pub name: Ident,
    /// Required: a column is always one of the five types.
    pub data_type: DataType,
    /// In source order, in any number: `NOT NULL` twice is two of them.
    pub constraints: Vec<ColumnConstraint>,
}

/// `[CONSTRAINT name] kind`: a constraint written after a column's type.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnConstraint {
    /// The name given with `CONSTRAINT name`.
    pub name: Option<Ident>,
    pub kind: ColumnConstraintKind,
    /// From `CONSTRAINT`, or the constraint's first word, to its last token.
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ColumnConstraintKind {
    /// `NOT NULL`
    NotNull,
    /// `PRIMARY KEY`, with nothing after it.
    PrimaryKey,
    /// `UNIQUE`
    Unique,
    /// `CHECK (expr)`. The parentheses belong to the constraint: the
    /// expression's span is what is between them.
    Check(Expr),
    /// `DEFAULT value`: a literal, `-` and a number, or `(expr)`. A signed
    /// number is the [`UnaryOp::Negate`] of a literal, or
    /// [`ExprKind::Integer`] holding `i64::MIN`. For `(expr)` the
    /// parentheses belong to the constraint, as for `CHECK`.
    Default(Expr),
    /// `COLLATE name`, the name kept as written.
    Collate(Ident),
    /// `REFERENCES table [(column, ...)] ...`
    References(Reference),
}

/// `[CONSTRAINT name] kind`: a constraint written after the columns of
/// `CREATE TABLE`.
#[derive(Debug, Clone, PartialEq)]
pub struct TableConstraint {
    /// The name given with `CONSTRAINT name`.
    pub name: Option<Ident>,
    pub kind: TableConstraintKind,
    /// From `CONSTRAINT`, or the constraint's first word, to its last token.
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TableConstraintKind {
    /// `PRIMARY KEY (column, ...)`, at least one.
    PrimaryKey(Vec<IndexedColumn>),
    /// `UNIQUE (column, ...)`, at least one.
    Unique(Vec<IndexedColumn>),
    /// `CHECK (expr)`. The expression's span is what is between the
    /// parentheses.
    Check(Expr),
    /// `FOREIGN KEY (column, ...) REFERENCES ...`, at least one column.
    ForeignKey {
        columns: Vec<Ident>,
        references: Reference,
    },
}

/// `REFERENCES table [(column, ...)] [ON DELETE action] [ON UPDATE action]`,
/// the two `ON` clauses in either order, each at most once.
#[derive(Debug, Clone, PartialEq)]
pub struct Reference {
    pub table: QualifiedName,
    /// Empty when no columns are written.
    pub columns: Vec<Ident>,
    pub on_delete: Option<ReferentialAction>,
    pub on_update: Option<ReferentialAction>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReferentialAction {
    /// `SET NULL`
    SetNull,
    /// `SET DEFAULT`
    SetDefault,
    /// `CASCADE`
    Cascade,
    /// `RESTRICT`
    Restrict,
    /// `NO ACTION`
    NoAction,
}

/// `name [COLLATE collation] [ASC | DESC]`: a column of an index, a
/// `PRIMARY KEY (...)` or a `UNIQUE (...)`. A column name, not an
/// expression.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexedColumn {
    pub name: Ident,
    pub collation: Option<Ident>,
    /// `Asc` when the direction is not written.
    pub order: SortOrder,
}

/// `DROP TABLE [IF EXISTS] name`
#[derive(Debug, Clone, PartialEq)]
pub struct DropTable {
    pub if_exists: bool,
    pub name: QualifiedName,
}

/// `ALTER TABLE name action`: one action a statement.
#[derive(Debug, Clone, PartialEq)]
pub struct AlterTable {
    pub name: QualifiedName,
    pub action: AlterAction,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AlterAction {
    /// `RENAME TO name`. The new name takes no schema qualifier.
    RenameTable(Ident),
    /// `RENAME [COLUMN] from TO to`
    RenameColumn { from: Ident, to: Ident },
    /// `ADD [COLUMN] column`
    AddColumn(ColumnDef),
    /// `DROP [COLUMN] name`
    DropColumn(Ident),
}

/// `CREATE [UNIQUE] INDEX [IF NOT EXISTS] name ON table (column, ...)
/// [WHERE expr]`. The index and the table each take a schema qualifier;
/// whether the two must agree is the SQL layer's.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateIndex {
    pub unique: bool,
    pub if_not_exists: bool,
    pub name: QualifiedName,
    pub table: QualifiedName,
    /// At least one.
    pub columns: Vec<IndexedColumn>,
    /// The `WHERE` of a partial index.
    pub selection: Option<Expr>,
}

/// `DROP INDEX [IF EXISTS] name`. It names no table.
#[derive(Debug, Clone, PartialEq)]
pub struct DropIndex {
    pub if_exists: bool,
    pub name: QualifiedName,
}

/// `select (UNION [ALL] select)* [ORDER BY order_by] [LIMIT limit]`
///
/// The statement itself and every subquery is a `Query`. `ORDER BY` and
/// `LIMIT` belong to the whole query, not to its last `SELECT`.
#[derive(Debug, Clone, PartialEq)]
pub struct Query {
    /// The first, and usually only, `SELECT`.
    pub select: Select,
    /// The `SELECT`s joined on with `UNION` or `UNION ALL`, in source order.
    /// They apply from left to right. A chain of any length is one flat
    /// list.
    pub compounds: Vec<CompoundSelect>,
    /// Empty when there is no `ORDER BY` clause.
    pub order_by: Vec<OrderByItem>,
    pub limit: Option<Limit>,
}

/// `op select`: one further `SELECT` of a compound query.
#[derive(Debug, Clone, PartialEq)]
pub struct CompoundSelect {
    pub op: CompoundOp,
    pub select: Select,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompoundOp {
    /// `UNION`: duplicate rows are removed.
    Union,
    /// `UNION ALL`: duplicate rows are kept.
    UnionAll,
}

/// `SELECT [DISTINCT | ALL] projection FROM from [WHERE selection]
/// [GROUP BY group_by] [HAVING having]`
#[derive(Debug, Clone, PartialEq)]
pub struct Select {
    /// Whether `SELECT DISTINCT` was written. `SELECT ALL` is the default
    /// spelled out, and leaves this unset.
    pub distinct: bool,
    pub projection: Vec<SelectItem>,
    /// The comma-separated items of the `FROM` clause, at least one. Their
    /// rows are combined as a cross product.
    pub from: Vec<FromItem>,
    pub selection: Option<Expr>,
    /// Empty when there is no `GROUP BY` clause.
    pub group_by: Vec<Expr>,
    /// The `HAVING` condition. It may be present without a `GROUP BY`, in
    /// which case all the rows form one group.
    pub having: Option<Expr>,
}

/// `LIMIT count [OFFSET offset]`. An offset cannot be written without a
/// limit.
#[derive(Debug, Clone, PartialEq)]
pub struct Limit {
    pub count: Expr,
    pub offset: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SelectItem {
    /// `*`
    Wildcard,
    /// `table.*`, where `table` is a table name or alias.
    QualifiedWildcard(Ident),
    /// `expr [[AS] alias]`
    Expr { expr: Expr, alias: Option<Ident> },
}

/// `table join*`: one comma-separated item of a `FROM` clause.
///
/// Joins belong to the item they are written in. In `FROM a, b JOIN c ON ...`
/// the join applies to `b` alone, not to the product of `a` and `b`, which is
/// why this is not a flat list of cross joins.
#[derive(Debug, Clone, PartialEq)]
pub struct FromItem {
    pub table: TableRef,
    /// In source order; each joins onto everything to its left in this item.
    pub joins: Vec<Join>,
}

/// A source of rows in `FROM` or `JOIN`.
#[derive(Debug, Clone, PartialEq)]
pub enum TableRef {
    /// `[schema.]name [[AS] alias]`. In an expression the table is named by
    /// its alias, or without one by `name` alone, never with the schema.
    Table {
        name: QualifiedName,
        alias: Option<Ident>,
    },
    /// `(subquery) [AS] alias`. The alias is required.
    Subquery { subquery: Box<Query>, alias: Ident },
}

/// `kind JOIN table [ON on]`
#[derive(Debug, Clone, PartialEq)]
pub struct Join {
    pub kind: JoinKind,
    pub table: TableRef,
    /// `None` for a `CROSS` join, which takes no condition, and `Some` for
    /// every other kind.
    pub on: Option<Expr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    /// `JOIN` or `INNER JOIN`
    Inner,
    /// `LEFT [OUTER] JOIN`
    Left,
    /// `RIGHT [OUTER] JOIN`
    Right,
    /// `FULL [OUTER] JOIN`
    Full,
    /// `CROSS JOIN`
    Cross,
}

/// `expr [ASC | DESC]`
#[derive(Debug, Clone, PartialEq)]
pub struct OrderByItem {
    pub expr: Expr,
    /// `Asc` when the direction is not written.
    pub order: SortOrder,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortOrder {
    Asc,
    Desc,
}

/// A name, as it was written in the source. The parser folds no case and
/// matches no names: that is the planner's, which may treat `"Users"` and
/// `Users` differently.
#[derive(Debug, Clone, PartialEq)]
pub struct Ident {
    /// The name. For a quoted identifier, the text between the quotes, with
    /// each `""` read as one `"`. Never empty.
    pub name: Box<str>,
    /// Whether the name was written in double quotes, as `"my table"`. A
    /// quoted name is always a name: never a keyword, a type name or
    /// `OFFSET`.
    pub quoted: bool,
    pub span: Span,
}

/// An expression and the source range it was parsed from.
///
/// Parentheses leave no node of their own; they only widen the span of the
/// expression they enclose.
#[derive(Debug, Clone, PartialEq)]
pub struct Expr {
    pub kind: ExprKind,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ExprKind {
    /// `NULL`
    Null,
    /// `TRUE` or `FALSE`: a BOOLEAN value, not the integer 1 or 0.
    Boolean(bool),
    /// An integer literal. It is never negative, with one exception:
    /// `-9223372036854775808` is `i64::MIN`, because its digits alone do not
    /// fit. Any other negative number is [`UnaryOp::Negate`] applied to a
    /// literal.
    Integer(i64),
    /// A REAL literal: one with a decimal point (`1.5`), an exponent (`1e3`)
    /// or both (`1.5E-3`). An exponent makes a REAL whatever the mantissa, so
    /// `1e3` is `1000.0` and not an integer. It is held as the nearest `f64`,
    /// which is always finite: a literal too large is refused, and one too
    /// small is zero.
    Decimal(f64),
    String(String),
    /// A blob literal, `x'0aff'` or `X'0AFF'`, as its bytes. `x''` is the
    /// empty blob.
    Blob(Vec<u8>),
    /// A bind parameter: `?`, `?1`, `:name`, `@name` or `$name`.
    Parameter(Parameter),
    /// `name` or `table.name`, where `table` is a table name or alias.
    Column {
        table: Option<Ident>,
        name: Ident,
    },
    Unary {
        op: UnaryOp,
        operand: Box<Expr>,
    },
    Binary {
        left: Box<Expr>,
        op: BinaryOp,
        right: Box<Expr>,
    },
    /// `a AND b AND ...` or `a OR b OR ...`: two or more operands joined by
    /// one logical operator, in source order.
    ///
    /// A chain is one flat list however long it is, so that it does not make
    /// the tree deeper. Parenthesised groups of the same operator are merged
    /// into the list, which is safe because `AND` and `OR` are associative:
    /// `(a AND b) AND c` and `a AND (b AND c)` both give the operands
    /// `[a, b, c]`. So an operand is never itself a list of the same operator.
    Logical {
        op: LogicalOp,
        operands: Vec<Expr>,
    },
    /// `name(args)`. The name is kept as written, quoted or not; it is not
    /// checked against any list of known functions. Quoting is how to call a
    /// function whose name is a keyword: `"left"(s, 1)`.
    Function {
        name: Ident,
        /// Whether the arguments began with `DISTINCT`, as in
        /// `COUNT(DISTINCT x)`. Never set with [`FunctionArgs::Wildcard`] or
        /// an empty list.
        distinct: bool,
        args: FunctionArgs,
    },
    /// `CAST(expr AS data_type)`
    Cast {
        expr: Box<Expr>,
        data_type: DataType,
    },
    /// `(subquery)` used as a value.
    Subquery(Box<Query>),
    /// `(e1, e2, ...)`: a row value, two elements or more, in source order. Its span
    /// runs from `(` to `)`, and `(e)` is `e`. It parses wherever an expression
    /// stands; where one may stand, and the lengths of two rows compared, are the SQL
    /// layer's to check.
    Row(Vec<Expr>),
    /// `EXISTS (subquery)`. `NOT EXISTS` is this wrapped in [`UnaryOp::Not`].
    Exists(Box<Query>),
    /// `expr [NOT] IN (list)`. The list may be empty: `a IN ()`. It is never
    /// just one [`ExprKind::Subquery`]; that is an [`ExprKind::InSubquery`].
    InList {
        expr: Box<Expr>,
        list: Vec<Expr>,
        negated: bool,
    },
    /// `expr [NOT] IN (subquery)`. As in SQLite, extra parentheses around the
    /// subquery change nothing: `a IN ((SELECT ...))` is this too.
    InSubquery {
        expr: Box<Expr>,
        subquery: Box<Query>,
        negated: bool,
    },
    /// `left op ANY (subquery)`, `left op SOME (subquery)` or `left op ALL (subquery)`.
    /// `op` is one of the six comparisons, never arithmetic. `SOME` is `ANY`. The
    /// quantifier takes `(SELECT ...)` and nothing else: no list, and no second pair of
    /// parentheses as `IN` takes.
    Quantified {
        left: Box<Expr>,
        op: BinaryOp,
        quantifier: Quantifier,
        subquery: Box<Query>,
    },
    /// `expr [NOT] LIKE pattern [ESCAPE escape]`
    Like {
        expr: Box<Expr>,
        pattern: Box<Expr>,
        escape: Option<Box<Expr>>,
        negated: bool,
    },
    /// `expr [NOT] REGEXP pattern`
    Regexp {
        expr: Box<Expr>,
        pattern: Box<Expr>,
        negated: bool,
    },
    /// `expr [NOT] BETWEEN low AND high`
    Between {
        expr: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
        negated: bool,
    },
    /// `expr COLLATE collation`. The collation name is kept as written, and
    /// may be quoted (`COLLATE "my collation"`); a string is not a name.
    Collate {
        expr: Box<Expr>,
        collation: Ident,
    },
    /// `expr IS [NOT] NULL`, or SQLite's postfix spellings `expr ISNULL` and
    /// `expr NOTNULL`.
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
    /// `expr IS [NOT] TRUE` or `expr IS [NOT] FALSE`, with `value` saying
    /// which was written.
    ///
    /// Unlike `expr = TRUE`, this test is never null, so `value` and
    /// `negated` cannot be folded together: when `expr` is null,
    /// `expr IS NOT TRUE` holds and `expr IS FALSE` does not.
    IsBoolean {
        expr: Box<Expr>,
        value: bool,
        negated: bool,
    },
}

/// A bind parameter: a placeholder whose value is supplied when the query
/// runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Parameter {
    /// `?`. The parser does not number these. In SQLite each one takes the
    /// number after the largest assigned so far.
    Positional,
    /// `?NNN`, from 1 to 32766.
    Numbered(u32),
    /// `:name`, `@name` or `$name`. `prefix` is the character that was
    /// written, which is part of the parameter's identity: `:a` and `@a` are
    /// different parameters.
    Named { prefix: char, name: String },
}

/// A type that `CAST` can convert to. The five are the types of the table
/// model, by name; this crate does not name them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataType {
    Integer,
    Real,
    Text,
    Blob,
    /// A type of its own, not a name for a number: a cast to it gives a
    /// BOOLEAN value.
    Boolean,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FunctionArgs {
    /// `*`, as in `COUNT(*)`.
    Wildcard,
    /// Zero or more expressions.
    List(Vec<Expr>),
}

/// The quantifier of an [`ExprKind::Quantified`]: `ANY` (written `ANY` or `SOME`) or
/// `ALL`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quantifier {
    Any,
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Not,
    Negate,
}

/// The operator of an [`ExprKind::Logical`] list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogicalOp {
    And,
    Or,
}

/// The operator of an [`ExprKind::Binary`] node. `AND` and `OR` are not
/// here; see [`ExprKind::Logical`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    Add,
    Subtract,
    Multiply,
    Divide,
}
