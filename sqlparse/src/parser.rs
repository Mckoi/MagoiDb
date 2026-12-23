//! Recursive descent for statements, Pratt parsing for expressions.

use crate::ast::{
    AlterAction, AlterTable, Assignment, BinaryOp, ColumnConstraint, ColumnConstraintKind,
    ColumnDef, CompoundOp, CompoundSelect, CreateIndex, CreateTable, CreateView, DataType, Delete,
    DropIndex, DropTable, DropView, Expr, ExprKind, FromItem, FunctionArgs, Ident, IndexedColumn,
    Insert, InsertSource, Join, JoinKind, Limit, LogicalOp, OrderByItem, QualifiedName, Quantifier,
    Query, Reference, ReferentialAction, Select, SelectItem, SortOrder, Statement, TableConstraint,
    TableConstraintKind, TableRef, UnaryOp, Update,
};
use crate::lexer::{self, Keyword, Token, TokenKind};
use crate::{ParseError, Span};

// Operator precedence follows SQLite. From loosest to tightest:
//
//   OR
//   AND
//   NOT
//   =  <>  !=  IS  [NOT] IN  [NOT] LIKE  [NOT] REGEXP  [NOT] BETWEEN
//   <  <=  >  >=
//   +  -
//   *  /
//   COLLATE
//   unary -
//
// The binary operators are rows of `infix_binding_power`. The constants
// below place the others on the same scale. A comparison followed by `ANY`,
// `SOME` or `ALL` and a subquery (`parse_quantified`) is on its comparison's
// level.

/// The operand of a prefix `NOT` takes everything tighter than `AND`.
const NOT_BINDING_POWER: u8 = 5;

/// `IS`, `ISNULL`, `NOTNULL`, `IN`, `LIKE`, `REGEXP` and `BETWEEN` sit on the
/// level of `=`.
const EQUALITY_BINDING_POWER: u8 = 7;

/// The power an operand to the right of one of those is parsed with. Only
/// tighter operators join it, so `a LIKE b < c` is `a LIKE (b < c)`, and a
/// following operator of the same level applies to the whole test.
const EQUALITY_OPERAND_POWER: u8 = 8;

/// The low bound of `BETWEEN` runs up to the `AND` that ends it, so it takes
/// everything tighter than `AND`, as the operand of `NOT` does.
const BETWEEN_LOW_POWER: u8 = 5;

const COLLATE_BINDING_POWER: u8 = 15;
const NEGATE_BINDING_POWER: u8 = 17;

/// Tighter than every infix and postfix operator, so that parsing with it
/// yields one prefix expression: the literal or signed number of a
/// `DEFAULT`, without the `COLLATE` or `NOT NULL` that may follow it.
const DEFAULT_BINDING_POWER: u8 = NEGATE_BINDING_POWER + 1;

/// The binding power of a keyword operator that is not plain
/// `expr op expr`, if `kind` starts one. An infix `NOT` starts `NOT IN`,
/// `NOT LIKE`, `NOT REGEXP` or `NOT BETWEEN`.
fn keyword_operator_power(kind: &TokenKind) -> Option<u8> {
    match kind {
        TokenKind::Keyword(
            Keyword::Not
            | Keyword::In
            | Keyword::Is
            | Keyword::Isnull
            | Keyword::Notnull
            | Keyword::Like
            | Keyword::Regexp
            | Keyword::Between,
        ) => Some(EQUALITY_BINDING_POWER),
        TokenKind::Keyword(Keyword::Collate) => Some(COLLATE_BINDING_POWER),
        _ => None,
    }
}

/// The comparison `kind` stands for, with its left binding power: one of the
/// six, which a quantifier may follow.
fn comparison(kind: &TokenKind) -> Option<(BinaryOp, u8)> {
    match infix_binding_power(kind)? {
        (
            Infix::Binary(
                op @ (BinaryOp::Eq
                | BinaryOp::NotEq
                | BinaryOp::Lt
                | BinaryOp::LtEq
                | BinaryOp::Gt
                | BinaryOp::GtEq),
            ),
            left_power,
            _,
        ) => Some((op, left_power)),
        _ => None,
    }
}

/// `statement` boxed in [`Statement::Explain`], with `estimate`: a function
/// of its own, not inlined, so that `parse_statement`'s frame, which sits
/// above the deepest recursion of a query, holds no more for `EXPLAIN` than
/// two flags.
#[inline(never)]
fn explained(statement: Statement, estimate: bool) -> Statement {
    Statement::Explain {
        estimate,
        statement: Box::new(statement),
    }
}

/// Caps recursion inside the parser, so that nesting cannot overflow the
/// parser's own stack. It is a budget of levels, not a count of parentheses.
/// A level is taken by each nested expression (`parse_subexpr`) and each
/// argument list or `IN` list, and `SUBQUERY_DEPTH_COST` levels by each
/// subquery. So a function call nested in a function call takes two, as does
/// a parenthesised operand on the right of a binary operator. The heavier a
/// construct is on the stack, the more levels it should take.
///
/// Subqueries get a second, lower cap because one level of subquery uses
/// several times the stack of one level of parentheses.
///
/// Both values come from measuring a debug build. The deepest inputs tried
/// (see `deepest_inputs_fit_on_a_1_mib_stack` in `tests/parse.rs`) can be
/// parsed, cloned and printed on 448 KiB of stack, but not on 384 KiB. On
/// Windows a thread's stack is rounded up to a multiple of 64 KiB, so the
/// 400 KiB measured before was 448 in fact. The deepest subqueries in `FROM`
/// are the case with the least room: of the 427 KB or so that a 448 KiB
/// thread can use, they take 417 KB as a statement and 419 KB as the query
/// of a view or of an `INSERT` (22 November 2026). So a kilobyte in a frame
/// that sits under a query matters; see `parse_statement`.
const MAX_EXPR_DEPTH: usize = 64;
const MAX_SUBQUERY_DEPTH: usize = 16;

/// How many levels of `MAX_EXPR_DEPTH` one subquery takes. A subquery level
/// puts several times as much on the parser's stack as a level of
/// parentheses, so it is charged more than one. It was 1 until `UNION` was
/// added and parsing the deepest inputs grew past 448 KiB, most likely
/// because splitting queries from their `SELECT`s added a frame to every
/// subquery level.
const SUBQUERY_DEPTH_COST: usize = 2;

/// Caps the height of a finished expression tree, which bounds the recursion
/// of anything that walks it: drop, `Clone`, `PartialEq`, `Debug` and the
/// planner. A chain of binary operators such as `a + b + c` is as tall as it
/// is long, so this also limits such a chain to 127 operators. Chains of
/// `AND` and `OR` are exempt: each is one flat list, one level tall.
///
/// Height is counted through subqueries: a subquery, whether in an expression
/// or in `FROM`, is one taller than the tallest expression anywhere inside
/// its `SELECT`. A function call, `IN` list or `AND`/`OR` list is one taller
/// than its tallest element.
///
/// The value comes from measuring a debug build; see `MAX_EXPR_DEPTH` for
/// what the deepest inputs need now. The SQL layer tests its own walks of
/// the tallest trees, in `src/sql/tests/depth.rs`.
///
/// It was 256 until the stack those traits need per level had grown, as
/// variants were added to `ExprKind`, to more than half of 1 MiB for the
/// tallest tree. Expect to revisit it as the AST grows.
const MAX_EXPR_HEIGHT: usize = 128;

const TOO_DEEP: &str = "expression is nested too deeply";
const SUBQUERIES_TOO_DEEP: &str = "subqueries are nested too deeply";

/// The height of a node whose tallest child has height `child_height`.
/// `operator` is blamed if that would make the tree too tall.
fn node_height(child_height: usize, operator: Span) -> Result<usize, ParseError> {
    if child_height >= MAX_EXPR_HEIGHT {
        Err(ParseError::new(TOO_DEEP, operator))
    } else {
        Ok(child_height + 1)
    }
}

/// An operator that takes an expression on each side.
#[derive(Clone, Copy)]
enum Infix {
    /// Builds an [`ExprKind::Binary`] node.
    Binary(BinaryOp),
    /// Extends an [`ExprKind::Logical`] list.
    Logical(LogicalOp),
}

/// The operator a token stands for in infix position, with its left and right
/// binding powers. A higher power binds tighter; `left < right` makes the
/// operator left-associative. Add a row to add a binary operator.
///
/// The keyword operators (`IN`, `IS`, `ISNULL`, `NOTNULL`, `LIKE`, `REGEXP`,
/// `BETWEEN`, `COLLATE`) are not here, because they are not plain `expr op expr`. See
/// `keyword_operator_power` and `parse_keyword_operator`.
fn infix_binding_power(kind: &TokenKind) -> Option<(Infix, u8, u8)> {
    use Infix::{Binary, Logical};
    let entry = match kind {
        TokenKind::Keyword(Keyword::Or) => (Logical(LogicalOp::Or), 1, 2),
        TokenKind::Keyword(Keyword::And) => (Logical(LogicalOp::And), 3, 4),
        TokenKind::Eq => (Binary(BinaryOp::Eq), 7, 8),
        TokenKind::NotEq => (Binary(BinaryOp::NotEq), 7, 8),
        TokenKind::Lt => (Binary(BinaryOp::Lt), 9, 10),
        TokenKind::LtEq => (Binary(BinaryOp::LtEq), 9, 10),
        TokenKind::Gt => (Binary(BinaryOp::Gt), 9, 10),
        TokenKind::GtEq => (Binary(BinaryOp::GtEq), 9, 10),
        TokenKind::Plus => (Binary(BinaryOp::Add), 11, 12),
        TokenKind::Minus => (Binary(BinaryOp::Subtract), 11, 12),
        TokenKind::Star => (Binary(BinaryOp::Multiply), 13, 14),
        TokenKind::Slash => (Binary(BinaryOp::Divide), 13, 14),
        _ => return None,
    };
    Some(entry)
}

/// Joins `left` and `right` with the infix operator written at `operator`.
fn join(
    boxes: &mut Boxes,
    infix: Infix,
    left: Parsed,
    right: Parsed,
    operator: Span,
) -> Result<Parsed, ParseError> {
    let op = match infix {
        Infix::Logical(op) => return join_logical(boxes, op, left, right, operator),
        Infix::Binary(op) => op,
    };
    let ((left, left_height), (right, right_height)) = (left, right);
    let height = node_height(left_height.max(right_height), operator)?;
    let span = Span::new(left.span.start, right.span.end);
    let kind = ExprKind::Binary { left, op, right };
    Ok((boxes.node(kind, span), height))
}

/// Joins `left` and `right` into one flat `AND` or `OR` list.
///
/// A chain `a AND b AND c` arrives here as `(a AND b)` then `c`, so the list
/// built so far is extended in place, which keeps a long chain linear to
/// parse. The list is one taller than its tallest operand however many
/// operands it has, which is what stops a long chain reaching the height
/// limit.
fn join_logical(
    boxes: &mut Boxes,
    op: LogicalOp,
    (mut left, left_height): Parsed,
    (right, right_height): Parsed,
    operator: Span,
) -> Result<Parsed, ParseError> {
    let span = Span::new(left.span.start, right.span.end);
    let right_tallest = logical_height(op, &right, right_height);
    let right = boxes.unbox(right);
    let height = node_height(
        logical_height(op, &left, left_height).max(right_tallest),
        operator,
    )?;
    // A list in progress is extended in its own box, so a chain costs no
    // allocation per operand beyond the list's own growth.
    if let ExprKind::Logical {
        op: inner,
        operands,
    } = &mut left.kind
        && *inner == op
    {
        push_logical_operand(op, operands, right);
        left.span = span;
        return Ok((left, height));
    }
    let mut operands = Vec::with_capacity(2);
    operands.push(boxes.unbox(left));
    push_logical_operand(op, &mut operands, right);
    let kind = ExprKind::Logical { op, operands };
    Ok((boxes.node(kind, span), height))
}

/// The height of the tallest operand that `expr` adds to a list of `op`:
/// its own operands if it is itself a list of `op`, otherwise `expr` alone.
fn logical_height(op: LogicalOp, expr: &Expr, height: usize) -> usize {
    match expr.kind {
        ExprKind::Logical { op: inner, .. } if inner == op => height - 1,
        _ => height,
    }
}

/// Adds `expr` to a list of `op`. If `expr` is itself a list of `op`, a
/// parenthesised group, its operands are added instead, so that lists of the
/// same operator never nest.
fn push_logical_operand(op: LogicalOp, operands: &mut Vec<Expr>, expr: Expr) {
    match expr.kind {
        ExprKind::Logical {
            op: inner,
            operands: inner_operands,
        } if inner == op => operands.extend(inner_operands),
        _ => operands.push(expr),
    }
}

/// The name `name`, written at `span`, quoted or not.
fn ident(name: Box<str>, quoted: bool, span: Span) -> Ident {
    Ident { name, quoted, span }
}

/// The subquery that `list` consists of, if it is exactly one scalar subquery
/// and nothing else. Otherwise the list comes back unchanged.
fn sole_subquery(list: Vec<Expr>) -> Result<Box<Query>, Vec<Expr>> {
    match <[Expr; 1]>::try_from(list) {
        Ok(
            [
                Expr {
                    kind: ExprKind::Subquery(subquery),
                    ..
                },
            ],
        ) => Ok(subquery),
        Ok(other) => Err(other.into()),
        Err(list) => Err(list),
    }
}

/// A parsed expression and the height of its tree. Both it and subqueries are
/// passed around boxed so that the parser's recursive stack frames stay small.
type Parsed = (Box<Expr>, usize);

/// Hands out `Box<Expr>` allocations. Expressions are parsed boxed but many
/// end up stored by value, in a `Vec<Expr>` or an `Option<Expr>`, which frees
/// the box. The last such allocation is kept and reused for the next node,
/// which saves an allocation for most list elements and clauses.
#[derive(Default)]
struct Boxes {
    spare: Option<Box<Expr>>,
}

impl Boxes {
    fn node(&mut self, kind: ExprKind, span: Span) -> Box<Expr> {
        let expr = Expr { kind, span };
        match self.spare.take() {
            Some(mut slot) => {
                *slot = expr;
                slot
            }
            None => Box::new(expr),
        }
    }

    /// An expression with no children.
    fn leaf(&mut self, kind: ExprKind, span: Span) -> Parsed {
        (self.node(kind, span), 1)
    }

    /// Moves the expression out of `boxed` and keeps the allocation.
    fn unbox(&mut self, mut boxed: Box<Expr>) -> Expr {
        const EMPTY: Expr = Expr {
            kind: ExprKind::Null,
            span: Span { start: 0, end: 0 },
        };
        let expr = std::mem::replace(&mut *boxed, EMPTY);
        self.spare = Some(boxed);
        expr
    }
}

pub(crate) struct Parser<'a> {
    src: &'a str,
    tokens: Vec<Token>,
    pos: usize,
    expr_depth: usize,
    subquery_depth: usize,
    boxes: Boxes,
}

impl<'a> Parser<'a> {
    pub(crate) fn new(src: &'a str) -> Result<Self, ParseError> {
        Ok(Self {
            src,
            tokens: lexer::tokenize(src)?,
            pos: 0,
            expr_depth: 0,
            subquery_depth: 0,
            boxes: Boxes::default(),
        })
    }

    /// Parses one statement, an optional `;`, and then requires end of input.
    ///
    /// The deepest recursion of a query runs below this frame, so each kind
    /// of statement is parsed by a function of its own and this one holds
    /// little. Every arm is one call that returns the `Result`, and the one
    /// `?` comes after the `match`: in a debug build a `?` in an arm keeps
    /// its own copies of the statement in this frame, about a kilobyte an
    /// arm, and the deepest query has only a few to spare on 448 KiB.
    ///
    /// `EXPLAIN` before the statement is a contextual word, the word only
    /// here, written bare, and `ESTIMATE` one only right after it: each is
    /// eaten before the `match`, a flag in this frame, and the statement is
    /// boxed in [`Statement::Explain`] after it, by [`explained`], which is
    /// not inlined. A second `EXPLAIN` is then a name where a statement
    /// should start.
    pub(crate) fn parse_statement(&mut self) -> Result<Statement, ParseError> {
        let explain = self.eat_word("EXPLAIN");
        let estimate = explain && self.eat_word("ESTIMATE");
        let parsed = match self.peek().kind {
            TokenKind::Keyword(Keyword::Select) => {
                self.parse_query().map(|(query, _)| Statement::Query(query))
            }
            TokenKind::Keyword(Keyword::Insert) => self.parse_insert(),
            TokenKind::Keyword(Keyword::Update) => self.parse_update(),
            TokenKind::Keyword(Keyword::Delete) => self.parse_delete(),
            TokenKind::Keyword(Keyword::Create) => self.parse_create(),
            TokenKind::Keyword(Keyword::Drop) => self.parse_drop(),
            TokenKind::Keyword(Keyword::Alter) => self.parse_alter_table(),
            TokenKind::Keyword(Keyword::Commit | Keyword::Rollback) => self.parse_transaction_end(),
            TokenKind::Ident { .. } if self.at_word("ANALYZE") => self.parse_analyze(explain),
            _ => Err(self.unexpected("a statement", self.peek())),
        };
        let statement = parsed?;
        self.eat(&TokenKind::Semicolon);
        self.expect(&TokenKind::Eof, "end of input")?;
        Ok(if explain {
            explained(statement, estimate)
        } else {
            statement
        })
    }

    /// Parses `INSERT INTO table [(column, ...)]` and then `VALUES row, ...`
    /// or a query. The table takes a schema qualifier and no alias.
    ///
    /// After the table, `(` always starts a column list, so
    /// `INSERT INTO t (SELECT ...)` is an error. The query is a top-level
    /// one, as a statement's is: it takes no level of either depth limit,
    /// and it recurses below this frame, which is why the rows of `VALUES`
    /// are parsed elsewhere.
    fn parse_insert(&mut self) -> Result<Statement, ParseError> {
        self.expect_keyword(Keyword::Insert)?;
        self.expect_keyword(Keyword::Into)?;
        let table = self.parse_qualified_name("a table name")?;
        let columns = if self.peek().kind == TokenKind::LParen {
            self.parse_column_names()?
        } else {
            Vec::new()
        };
        let source = if self.eat_keyword(Keyword::Values) {
            InsertSource::Values(self.parse_values_rows()?)
        } else if self.at_keyword(Keyword::Select) {
            InsertSource::Query(self.parse_query()?.0)
        } else {
            let token = self.bump();
            return Err(self.unexpected("`VALUES` or `SELECT`", &token));
        };
        Ok(Statement::Insert(Insert {
            table,
            columns,
            source,
        }))
    }

    /// Parses `row, ...` after `VALUES`, at least one row. A plain loop, so
    /// a statement of any number of rows takes no more stack than one. The
    /// rows need not be of one length: that is the SQL layer's to check.
    fn parse_values_rows(&mut self) -> Result<Vec<Vec<Expr>>, ParseError> {
        let mut rows = vec![self.parse_values_row()?];
        while self.eat(&TokenKind::Comma) {
            rows.push(self.parse_values_row()?);
        }
        Ok(rows)
    }

    /// Parses `(expr, ...)`, one row of `VALUES`, at least one value.
    ///
    /// A row takes no level of `MAX_EXPR_DEPTH`, unlike the argument list of
    /// `parse_expr_list`: a row is not an expression and cannot hold another
    /// row, so nothing nests through it. Each value is a whole expression
    /// with the levels a `WHERE` gives it, and `parse_expr` hands its box
    /// back for the next.
    fn parse_values_row(&mut self) -> Result<Vec<Expr>, ParseError> {
        self.expect(&TokenKind::LParen, "`(`")?;
        let mut row = vec![self.parse_expr(&mut 0)?];
        while self.eat(&TokenKind::Comma) {
            row.push(self.parse_expr(&mut 0)?);
        }
        self.expect(&TokenKind::RParen, "`,` or `)`")?;
        Ok(row)
    }

    /// Parses `UPDATE table SET column = expr, ... [WHERE expr]` and the
    /// tail of a write. The table takes a schema qualifier and no alias.
    fn parse_update(&mut self) -> Result<Statement, ParseError> {
        self.expect_keyword(Keyword::Update)?;
        let table = self.parse_qualified_name("a table name")?;
        self.expect_keyword(Keyword::Set)?;
        let assignments = self.parse_list(Self::parse_assignment)?;
        let selection = if self.eat_keyword(Keyword::Where) {
            Some(self.parse_expr(&mut 0)?)
        } else {
            None
        };
        let (order_by, limit) = self.parse_write_limit()?;
        Ok(Statement::Update(Update {
            table,
            assignments,
            selection,
            order_by,
            limit,
        }))
    }

    /// Parses `column = expr` or `(column, ...) = expr`, one assignment of a `SET`.
    /// Each column is one name, with no qualifier; `(a) = expr` is `a = expr`. The `=`
    /// is the token: what follows it is a whole expression, so `a = b = c` sets `a` to
    /// the comparison. What a list of names is given is the SQL layer's to check.
    fn parse_assignment(&mut self) -> Result<Assignment, ParseError> {
        let columns = if self.peek().kind == TokenKind::LParen {
            self.parse_column_names()?
        } else {
            vec![self.parse_ident("a column name")?]
        };
        self.expect(&TokenKind::Eq, "`=`")?;
        let value = self.parse_expr(&mut 0)?;
        Ok(Assignment { columns, value })
    }

    /// Parses `DELETE FROM table [WHERE expr]` and the tail of a write. The
    /// table takes a schema qualifier and no alias.
    fn parse_delete(&mut self) -> Result<Statement, ParseError> {
        self.expect_keyword(Keyword::Delete)?;
        self.expect_keyword(Keyword::From)?;
        let table = self.parse_qualified_name("a table name")?;
        let selection = if self.eat_keyword(Keyword::Where) {
            Some(self.parse_expr(&mut 0)?)
        } else {
            None
        };
        let (order_by, limit) = self.parse_write_limit()?;
        Ok(Statement::Delete(Delete {
            table,
            selection,
            order_by,
            limit,
        }))
    }

    /// Parses the tail of an `UPDATE` or a `DELETE`, a query's:
    /// `[[ORDER BY item, ...] LIMIT count [OFFSET offset]]`. An `ORDER BY`
    /// needs a `LIMIT`: alone it changes nothing a statement can see. No
    /// `Select` needs the heights, which `node_height` checks as each node
    /// is built.
    fn parse_write_limit(&mut self) -> Result<(Vec<OrderByItem>, Option<Limit>), ParseError> {
        let order_by = if self.eat_keyword(Keyword::Order) {
            self.expect_keyword(Keyword::By)?;
            self.parse_list(|parser| parser.parse_order_by_item(&mut 0))?
        } else {
            Vec::new()
        };
        if !order_by.is_empty() {
            self.expect_keyword(Keyword::Limit)?;
            return Ok((order_by, Some(self.parse_limit(&mut 0)?)));
        }
        let limit = if self.eat_keyword(Keyword::Limit) {
            Some(self.parse_limit(&mut 0)?)
        } else {
            None
        };
        Ok((order_by, limit))
    }

    /// Parses `ANALYZE [table]` (`docs/sql-statistics-plan.md`, section 6).
    /// `ANALYZE` is a contextual word, the word only as a statement's first
    /// token, and the next token is it; nothing follows the name. After
    /// `EXPLAIN` or `EXPLAIN ESTIMATE` it is refused, whatever follows, at
    /// the word: the spelling is kept for a statement run with its counts.
    fn parse_analyze(&mut self, explained: bool) -> Result<Statement, ParseError> {
        let word = self.bump();
        if explained {
            return Err(ParseError::new(
                "`EXPLAIN ANALYZE` is not supported",
                word.span,
            ));
        }
        if matches!(self.peek().kind, TokenKind::Eof | TokenKind::Semicolon) {
            return Ok(Statement::Analyze(None));
        }
        Ok(Statement::Analyze(Some(
            self.parse_qualified_name("a table name")?,
        )))
    }

    /// Parses `COMMIT` or `ROLLBACK`, the bare word. The next token is one
    /// of the two.
    fn parse_transaction_end(&mut self) -> Result<Statement, ParseError> {
        match self.bump().kind {
            TokenKind::Keyword(Keyword::Commit) => Ok(Statement::Commit),
            _ => Ok(Statement::Rollback),
        }
    }

    /// Parses `CREATE TABLE ...`, `CREATE [UNIQUE] INDEX ...` or
    /// `CREATE VIEW ...`. `VIEW` is a contextual word; no name can stand
    /// after `CREATE`, so bare it is always the word.
    ///
    /// A view's query recurses below this frame, so each kind is handed on
    /// with a plain `return`, which keeps no copy of the statement here.
    fn parse_create(&mut self) -> Result<Statement, ParseError> {
        self.expect_keyword(Keyword::Create)?;
        if self.eat_keyword(Keyword::Table) {
            return self.parse_create_table();
        }
        if self.eat_word("VIEW") {
            return self.parse_create_view();
        }
        let unique = self.eat_keyword(Keyword::Unique);
        if !unique && !self.at_keyword(Keyword::Index) {
            let token = self.bump();
            return Err(self.unexpected("`TABLE`, `UNIQUE`, `INDEX` or `VIEW`", &token));
        }
        self.expect_keyword(Keyword::Index)?;
        self.parse_create_index(unique)
    }

    /// Parses `[IF NOT EXISTS] name [(column, ...)] AS query` after
    /// `CREATE VIEW`. The query is a top-level one, as a statement's is: it
    /// takes no level of either depth limit. It starts with `SELECT`, so
    /// `AS (SELECT ...)` is an error.
    fn parse_create_view(&mut self) -> Result<Statement, ParseError> {
        let if_not_exists = self.parse_if_not_exists()?;
        let name = self.parse_qualified_name("a view name")?;
        let columns = if self.peek().kind == TokenKind::LParen {
            self.parse_column_names()?
        } else {
            Vec::new()
        };
        self.expect_keyword(Keyword::As)?;
        let (query, _) = self.parse_query()?;
        Ok(Statement::CreateView(CreateView {
            if_not_exists,
            name,
            columns,
            query,
        }))
    }

    /// Parses `DROP TABLE [IF EXISTS] name`, `DROP INDEX [IF EXISTS] name`
    /// or `DROP VIEW [IF EXISTS] name`.
    fn parse_drop(&mut self) -> Result<Statement, ParseError> {
        enum Dropped {
            Table,
            Index,
            View,
        }
        self.expect_keyword(Keyword::Drop)?;
        // `VIEW` is a contextual word, so it is looked for before the token
        // is taken.
        let view = self.at_word("VIEW");
        let token = self.bump();
        let (dropped, expected) = match token.kind {
            TokenKind::Keyword(Keyword::Table) => (Dropped::Table, "a table name"),
            TokenKind::Keyword(Keyword::Index) => (Dropped::Index, "an index name"),
            _ if view => (Dropped::View, "a view name"),
            _ => return Err(self.unexpected("`TABLE`, `INDEX` or `VIEW`", &token)),
        };
        let if_exists = self.eat_word("IF");
        if if_exists {
            self.expect_keyword(Keyword::Exists)?;
        }
        let name = self.parse_qualified_name(expected)?;
        Ok(match dropped {
            Dropped::Table => Statement::DropTable(DropTable { if_exists, name }),
            Dropped::Index => Statement::DropIndex(DropIndex { if_exists, name }),
            Dropped::View => Statement::DropView(DropView { if_exists, name }),
        })
    }

    /// Parses `[IF NOT EXISTS] name (column, ... [, table_constraint, ...])`
    /// after `CREATE TABLE`. Every column comes before every table
    /// constraint, and there is at least one column.
    fn parse_create_table(&mut self) -> Result<Statement, ParseError> {
        let if_not_exists = self.parse_if_not_exists()?;
        let name = self.parse_qualified_name("a table name")?;
        self.expect(&TokenKind::LParen, "`(`")?;
        let mut columns = vec![self.parse_column_def()?];
        let mut constraints = Vec::new();
        while self.eat(&TokenKind::Comma) {
            // With the words that start a table constraint reserved, the
            // first token says which an element is: a name starts a column.
            if self.at_table_constraint() {
                constraints.push(self.parse_table_constraint()?);
            } else if !constraints.is_empty() {
                let token = self.bump();
                return Err(self.unexpected("a table constraint", &token));
            } else if matches!(self.peek().kind, TokenKind::Ident { .. }) {
                columns.push(self.parse_column_def()?);
            } else {
                let token = self.bump();
                return Err(self.unexpected("a column or a table constraint", &token));
            }
        }
        if self.peek().kind != TokenKind::RParen {
            let expected = if constraints.is_empty() {
                "a column constraint, `,` or `)`"
            } else {
                "`,` or `)`"
            };
            let token = self.bump();
            return Err(self.unexpected(expected, &token));
        }
        self.bump(); // `)`
        Ok(Statement::CreateTable(CreateTable {
            if_not_exists,
            name,
            columns,
            constraints,
        }))
    }

    /// Parses `name type constraint*`: a column of `CREATE TABLE` or of
    /// `ALTER TABLE ... ADD`. The constraints end at the first token that
    /// cannot start one, which the caller then checks.
    fn parse_column_def(&mut self) -> Result<ColumnDef, ParseError> {
        let name = self.parse_ident("a column name")?;
        let data_type = self.parse_data_type()?;
        let mut constraints = Vec::new();
        while self.at_column_constraint() {
            constraints.push(self.parse_column_constraint()?);
        }
        Ok(ColumnDef {
            name,
            data_type,
            constraints,
        })
    }

    fn at_column_constraint(&self) -> bool {
        matches!(
            self.peek().kind,
            TokenKind::Keyword(
                Keyword::Constraint
                    | Keyword::Not
                    | Keyword::Primary
                    | Keyword::Unique
                    | Keyword::Check
                    | Keyword::Default
                    | Keyword::Collate
                    | Keyword::References
            )
        )
    }

    fn at_table_constraint(&self) -> bool {
        matches!(
            self.peek().kind,
            TokenKind::Keyword(
                Keyword::Constraint
                    | Keyword::Primary
                    | Keyword::Unique
                    | Keyword::Check
                    | Keyword::Foreign
            )
        )
    }

    /// Parses `[CONSTRAINT name]` before a constraint.
    fn parse_constraint_name(&mut self) -> Result<Option<Ident>, ParseError> {
        if self.eat_keyword(Keyword::Constraint) {
            self.parse_ident("a constraint name").map(Some)
        } else {
            Ok(None)
        }
    }

    /// Parses `[CONSTRAINT name] kind` after a column's type. The next token
    /// is one `at_column_constraint` accepts.
    fn parse_column_constraint(&mut self) -> Result<ColumnConstraint, ParseError> {
        let start = self.peek().span.start;
        let name = self.parse_constraint_name()?;
        let token = self.bump();
        let kind = match token.kind {
            TokenKind::Keyword(Keyword::Not) => {
                self.expect_keyword(Keyword::Null)?;
                ColumnConstraintKind::NotNull
            }
            TokenKind::Keyword(Keyword::Primary) => {
                self.expect_word("KEY")?;
                ColumnConstraintKind::PrimaryKey
            }
            TokenKind::Keyword(Keyword::Unique) => ColumnConstraintKind::Unique,
            TokenKind::Keyword(Keyword::Check) => {
                ColumnConstraintKind::Check(self.parse_parenthesised_expr()?)
            }
            TokenKind::Keyword(Keyword::Default) => {
                ColumnConstraintKind::Default(self.parse_default()?)
            }
            TokenKind::Keyword(Keyword::Collate) => {
                ColumnConstraintKind::Collate(self.parse_ident("a collation name")?)
            }
            TokenKind::Keyword(Keyword::References) => {
                ColumnConstraintKind::References(self.parse_references()?)
            }
            // Only after `CONSTRAINT name`, which must be followed by a
            // constraint.
            _ => return Err(self.unexpected("a column constraint", &token)),
        };
        let span = Span::new(start, self.last_end());
        Ok(ColumnConstraint { name, kind, span })
    }

    /// Parses `[CONSTRAINT name] kind` after the columns of `CREATE TABLE`.
    /// The next token is one `at_table_constraint` accepts.
    fn parse_table_constraint(&mut self) -> Result<TableConstraint, ParseError> {
        let start = self.peek().span.start;
        let name = self.parse_constraint_name()?;
        let token = self.bump();
        let kind = match token.kind {
            TokenKind::Keyword(Keyword::Primary) => {
                self.expect_word("KEY")?;
                TableConstraintKind::PrimaryKey(self.parse_indexed_columns()?)
            }
            TokenKind::Keyword(Keyword::Unique) => {
                TableConstraintKind::Unique(self.parse_indexed_columns()?)
            }
            TokenKind::Keyword(Keyword::Check) => {
                TableConstraintKind::Check(self.parse_parenthesised_expr()?)
            }
            TokenKind::Keyword(Keyword::Foreign) => {
                self.expect_word("KEY")?;
                let columns = self.parse_column_names()?;
                self.expect_keyword(Keyword::References)?;
                let references = self.parse_references()?;
                TableConstraintKind::ForeignKey {
                    columns,
                    references,
                }
            }
            // Only after `CONSTRAINT name`, which must be followed by a
            // constraint.
            _ => return Err(self.unexpected("a table constraint", &token)),
        };
        let span = Span::new(start, self.last_end());
        Ok(TableConstraint { name, kind, span })
    }

    /// Parses `(expr)`, the condition of a `CHECK` or the value of a
    /// `DEFAULT (...)`. The parentheses are the constraint's: a subquery
    /// needs its own, `CHECK ((SELECT ...))`, as in SQLite.
    fn parse_parenthesised_expr(&mut self) -> Result<Expr, ParseError> {
        self.expect(&TokenKind::LParen, "`(`")?;
        let expr = self.parse_expr(&mut 0)?;
        self.expect(&TokenKind::RParen, "`)`")?;
        Ok(expr)
    }

    /// Parses the value after `DEFAULT`: a literal, `-` and a number, or
    /// `(expr)`.
    ///
    /// Not a whole expression, which would take what follows as its own: in
    /// `DEFAULT 'a' COLLATE nocase`, `COLLATE` would be the operator on
    /// `'a'`, where it is the column's collation. So the form is decided by
    /// the tokens ahead, and a literal or a signed number is then parsed as
    /// one prefix expression, binding tighter than every operator.
    fn parse_default(&mut self) -> Result<Expr, ParseError> {
        let is_number = |kind: &TokenKind| {
            matches!(
                kind,
                TokenKind::Integer(_) | TokenKind::IntegerMinMagnitude | TokenKind::Decimal(_)
            )
        };
        let next = &self.peek().kind;
        let open = *next == TokenKind::LParen;
        let minus = *next == TokenKind::Minus;
        let literal = is_number(next)
            || matches!(
                next,
                TokenKind::String(_)
                    | TokenKind::Blob(_)
                    | TokenKind::Keyword(Keyword::Null | Keyword::True | Keyword::False)
            );
        if open {
            return self.parse_parenthesised_expr();
        }
        if minus && !is_number(self.peek_at(1)) {
            self.bump(); // `-`
            let token = self.bump();
            return Err(self.unexpected("a number", &token));
        }
        if !literal && !minus {
            let token = self.bump();
            return Err(self.unexpected("a literal, a signed number or `(`", &token));
        }
        let (expr, _) = self.parse_subexpr(DEFAULT_BINDING_POWER)?;
        Ok(self.boxes.unbox(expr))
    }

    /// Parses `REFERENCES`' tail after the keyword: `table [(column, ...)]`
    /// and then `ON DELETE action` and `ON UPDATE action`, in either order,
    /// each at most once.
    fn parse_references(&mut self) -> Result<Reference, ParseError> {
        let table = self.parse_qualified_name("a table name")?;
        let columns = if self.peek().kind == TokenKind::LParen {
            self.parse_column_names()?
        } else {
            Vec::new()
        };
        let mut on_delete = None;
        let mut on_update = None;
        while self.at_keyword(Keyword::On) {
            let on = self.bump().span;
            let token = self.bump();
            let (slot, clause) = match token.kind {
                TokenKind::Keyword(Keyword::Delete) => (&mut on_delete, "`ON DELETE`"),
                TokenKind::Keyword(Keyword::Update) => (&mut on_update, "`ON UPDATE`"),
                _ => return Err(self.unexpected("`DELETE` or `UPDATE`", &token)),
            };
            if slot.is_some() {
                let span = Span::new(on.start, token.span.end);
                return Err(ParseError::new(format!("{clause} is given twice"), span));
            }
            *slot = Some(self.parse_referential_action()?);
        }
        Ok(Reference {
            table,
            columns,
            on_delete,
            on_update,
        })
    }

    /// Parses `SET NULL`, `SET DEFAULT`, `CASCADE`, `RESTRICT` or
    /// `NO ACTION`. All but `SET` are contextual words.
    fn parse_referential_action(&mut self) -> Result<ReferentialAction, ParseError> {
        if self.eat_keyword(Keyword::Set) {
            let token = self.bump();
            return match token.kind {
                TokenKind::Keyword(Keyword::Null) => Ok(ReferentialAction::SetNull),
                TokenKind::Keyword(Keyword::Default) => Ok(ReferentialAction::SetDefault),
                _ => Err(self.unexpected("`NULL` or `DEFAULT`", &token)),
            };
        }
        if self.eat_word("CASCADE") {
            return Ok(ReferentialAction::Cascade);
        }
        if self.eat_word("RESTRICT") {
            return Ok(ReferentialAction::Restrict);
        }
        if self.eat_word("NO") {
            self.expect_word("ACTION")?;
            return Ok(ReferentialAction::NoAction);
        }
        let token = self.bump();
        let expected = "`SET NULL`, `SET DEFAULT`, `CASCADE`, `RESTRICT` or `NO ACTION`";
        Err(self.unexpected(expected, &token))
    }

    /// Parses `(name, ...)`, at least one: the columns of a foreign key and
    /// of the table it references, of an `INSERT` and of a view.
    fn parse_column_names(&mut self) -> Result<Vec<Ident>, ParseError> {
        self.expect(&TokenKind::LParen, "`(`")?;
        let names = self.parse_list(|parser| parser.parse_ident("a column name"))?;
        self.expect(&TokenKind::RParen, "`,` or `)`")?;
        Ok(names)
    }

    /// Parses `(indexed_column, ...)`, at least one: the columns of an
    /// index, a `PRIMARY KEY (...)` or a `UNIQUE (...)`.
    fn parse_indexed_columns(&mut self) -> Result<Vec<IndexedColumn>, ParseError> {
        self.expect(&TokenKind::LParen, "`(`")?;
        let columns = self.parse_list(Self::parse_indexed_column)?;
        self.expect(&TokenKind::RParen, "`,` or `)`")?;
        Ok(columns)
    }

    /// Parses `name [COLLATE collation] [ASC | DESC]`. A column name, not an
    /// expression.
    fn parse_indexed_column(&mut self) -> Result<IndexedColumn, ParseError> {
        let name = self.parse_ident("a column name")?;
        let collation = if self.eat_keyword(Keyword::Collate) {
            Some(self.parse_ident("a collation name")?)
        } else {
            None
        };
        let order = if self.eat_keyword(Keyword::Desc) {
            SortOrder::Desc
        } else {
            self.eat_keyword(Keyword::Asc);
            SortOrder::Asc
        };
        Ok(IndexedColumn {
            name,
            collation,
            order,
        })
    }

    /// Parses `[IF NOT EXISTS] name ON table (column, ...) [WHERE expr]`
    /// after `CREATE [UNIQUE] INDEX`. The index and the table each take a
    /// schema qualifier.
    fn parse_create_index(&mut self, unique: bool) -> Result<Statement, ParseError> {
        let if_not_exists = self.parse_if_not_exists()?;
        let name = self.parse_qualified_name("an index name")?;
        self.expect_keyword(Keyword::On)?;
        let table = self.parse_qualified_name("a table name")?;
        let columns = self.parse_indexed_columns()?;
        let selection = if self.eat_keyword(Keyword::Where) {
            Some(self.parse_expr(&mut 0)?)
        } else {
            None
        };
        Ok(Statement::CreateIndex(CreateIndex {
            unique,
            if_not_exists,
            name,
            table,
            columns,
            selection,
        }))
    }

    /// Parses `ALTER TABLE name action`, one action: `RENAME TO name`,
    /// `RENAME [COLUMN] from TO to`, `ADD [COLUMN] column` or
    /// `DROP [COLUMN] name`. `RENAME` and `COLUMN` are contextual words, and
    /// a bare `column` after `ADD`, `DROP` or `RENAME` is always the word.
    fn parse_alter_table(&mut self) -> Result<Statement, ParseError> {
        self.expect_keyword(Keyword::Alter)?;
        self.expect_keyword(Keyword::Table)?;
        let name = self.parse_qualified_name("a table name")?;
        let action = if self.eat_word("RENAME") {
            if self.eat_keyword(Keyword::To) {
                AlterAction::RenameTable(self.parse_ident("a table name")?)
            } else {
                // Before the column, `TO` and `COLUMN` could stand too.
                let expected = if self.eat_word("COLUMN") {
                    "a column name"
                } else {
                    "`TO`, `COLUMN` or a column name"
                };
                let from = self.parse_ident(expected)?;
                self.expect_keyword(Keyword::To)?;
                let to = self.parse_ident("a column name")?;
                AlterAction::RenameColumn { from, to }
            }
        } else if self.eat_keyword(Keyword::Add) {
            self.eat_word("COLUMN");
            let column = self.parse_column_def()?;
            // The column's constraints end at a token that cannot start one,
            // which must then end the statement.
            if !matches!(self.peek().kind, TokenKind::Semicolon | TokenKind::Eof) {
                let token = self.bump();
                return Err(self.unexpected("a column constraint or end of input", &token));
            }
            AlterAction::AddColumn(column)
        } else if self.eat_keyword(Keyword::Drop) {
            self.eat_word("COLUMN");
            AlterAction::DropColumn(self.parse_ident("a column name")?)
        } else {
            let token = self.bump();
            return Err(self.unexpected("`RENAME`, `ADD` or `DROP`", &token));
        };
        Ok(Statement::AlterTable(AlterTable { name, action }))
    }

    /// Parses `[IF NOT EXISTS]` after `CREATE TABLE`, `CREATE [UNIQUE] INDEX`
    /// or `CREATE VIEW`. `IF` is not a reserved word: bare, it is always the
    /// word here, so `CREATE TABLE if (...)` is an error and a table called
    /// `if` is written quoted.
    fn parse_if_not_exists(&mut self) -> Result<bool, ParseError> {
        let present = self.eat_word("IF");
        if present {
            self.expect_keyword(Keyword::Not)?;
            self.expect_keyword(Keyword::Exists)?;
        }
        Ok(present)
    }

    /// Parses `[schema.]name`: a table, a view or an index, wherever a
    /// statement names one. `expected` names what the name is of. At most
    /// two parts: a second `.` is left for the caller to refuse.
    fn parse_qualified_name(&mut self, expected: &str) -> Result<QualifiedName, ParseError> {
        let first = self.parse_ident(expected)?;
        if !self.eat(&TokenKind::Dot) {
            return Ok(QualifiedName {
                schema: None,
                name: first,
            });
        }
        let name = self.parse_ident(expected)?;
        Ok(QualifiedName {
            schema: Some(Box::new(first)),
            name,
        })
    }

    /// Parses a query, either the statement or a subquery: one or more
    /// `SELECT`s joined by `UNION [ALL]`, then the `ORDER BY` and `LIMIT`
    /// that apply to the whole of it. Returns it with the height of the
    /// tallest expression anywhere in it.
    fn parse_query(&mut self) -> Result<(Box<Query>, usize), ParseError> {
        let mut tallest = 0;
        let select = self.parse_select(&mut tallest)?;

        // A loop, so a chain of UNIONs is a flat list and takes no more
        // stack than one.
        let mut compounds = Vec::new();
        while self.eat_keyword(Keyword::Union) {
            let op = if self.eat_keyword(Keyword::All) {
                CompoundOp::UnionAll
            } else {
                CompoundOp::Union
            };
            let select = self.parse_select(&mut tallest)?;
            compounds.push(CompoundSelect { op, select });
        }

        let order_by = if self.eat_keyword(Keyword::Order) {
            self.expect_keyword(Keyword::By)?;
            self.parse_list(|parser| parser.parse_order_by_item(&mut tallest))?
        } else {
            Vec::new()
        };

        let limit = if self.eat_keyword(Keyword::Limit) {
            Some(self.parse_limit(&mut tallest)?)
        } else {
            None
        };

        let query = Box::new(Query {
            select,
            compounds,
            order_by,
            limit,
        });
        Ok((query, tallest))
    }

    /// Parses one `SELECT`, up to and including its `HAVING` clause. Raises
    /// `tallest` to the height of its tallest expression.
    fn parse_select(&mut self, tallest: &mut usize) -> Result<Select, ParseError> {
        self.expect_keyword(Keyword::Select)?;
        let distinct = self.eat_keyword(Keyword::Distinct);
        if !distinct {
            self.eat_keyword(Keyword::All);
        }
        let projection = self.parse_list(|parser| parser.parse_select_item(tallest))?;

        // A plain loop, not `parse_list`: subqueries in FROM recurse through
        // here, and `parse_list` with its closure would add two frames to the
        // stack per level.
        self.expect_keyword(Keyword::From)?;
        let mut from = vec![self.parse_from_item(tallest)?];
        while self.eat(&TokenKind::Comma) {
            from.push(self.parse_from_item(tallest)?);
        }

        let selection = if self.eat_keyword(Keyword::Where) {
            Some(self.parse_expr(tallest)?)
        } else {
            None
        };

        let group_by = if self.eat_keyword(Keyword::Group) {
            self.expect_keyword(Keyword::By)?;
            self.parse_list(|parser| parser.parse_expr(tallest))?
        } else {
            Vec::new()
        };

        let having = if self.eat_keyword(Keyword::Having) {
            Some(self.parse_expr(tallest)?)
        } else {
            None
        };

        Ok(Select {
            distinct,
            projection,
            from,
            selection,
            group_by,
            having,
        })
    }

    /// Parses `count [OFFSET offset]` after `LIMIT`, of a query or of a
    /// write.
    fn parse_limit(&mut self, tallest: &mut usize) -> Result<Limit, ParseError> {
        let count = self.parse_expr(tallest)?;
        // `OFFSET` is not a reserved word, so that `offset` stays usable as a
        // column name. It is an identifier that only has a meaning here,
        // where no name can follow. Quoted, it is a name, so `"offset"` is
        // not it.
        let offset = if self.eat_word("OFFSET") {
            Some(self.parse_expr(tallest)?)
        } else {
            None
        };
        Ok(Limit { count, offset })
    }

    /// Parses one or more comma-separated items.
    fn parse_list<T>(
        &mut self,
        mut parse_item: impl FnMut(&mut Self) -> Result<T, ParseError>,
    ) -> Result<Vec<T>, ParseError> {
        let mut items = vec![parse_item(self)?];
        while self.eat(&TokenKind::Comma) {
            items.push(parse_item(self)?);
        }
        Ok(items)
    }

    /// `table join*`: one comma-separated item of a `FROM` clause.
    fn parse_from_item(&mut self, tallest: &mut usize) -> Result<FromItem, ParseError> {
        let table = self.parse_table_ref(tallest)?;
        let mut joins = Vec::new();
        while let Some(kind) = self.parse_join_kind()? {
            let table = self.parse_table_ref(tallest)?;
            let on = if kind == JoinKind::Cross {
                None
            } else {
                self.expect_keyword(Keyword::On)?;
                Some(self.parse_expr(tallest)?)
            };
            joins.push(Join { kind, table, on });
        }
        Ok(FromItem { table, joins })
    }

    /// `*`, `table.*` or `expr [[AS] alias]`.
    fn parse_select_item(&mut self, tallest: &mut usize) -> Result<SelectItem, ParseError> {
        if self.eat(&TokenKind::Star) {
            return Ok(SelectItem::Wildcard);
        }
        let is_qualified_wildcard = matches!(self.peek().kind, TokenKind::Ident { .. })
            && *self.peek_at(1) == TokenKind::Dot
            && *self.peek_at(2) == TokenKind::Star;
        if is_qualified_wildcard {
            let table = self.parse_ident("a table name")?;
            self.bump(); // `.`
            self.bump(); // `*`
            return Ok(SelectItem::QualifiedWildcard(table));
        }
        let expr = self.parse_expr(tallest)?;
        let alias = self.parse_alias("a column alias")?;
        Ok(SelectItem::Expr { expr, alias })
    }

    /// `[schema.]name [[AS] alias]` or `(subquery) [AS] alias`. A subquery
    /// makes the enclosing `SELECT` one taller than the subquery, so
    /// `tallest` is raised to match.
    fn parse_table_ref(&mut self, tallest: &mut usize) -> Result<TableRef, ParseError> {
        if self.peek().kind != TokenKind::LParen {
            let name = self.parse_qualified_name("a table name")?;
            let alias = self.parse_alias("a table alias")?;
            return Ok(TableRef::Table { name, alias });
        }
        let open = self.bump().span;
        let (subquery, subquery_height, _) = self.parse_subquery(open)?;
        *tallest = node_height(subquery_height, open)?.max(*tallest);
        self.eat_keyword(Keyword::As);
        let alias = self.parse_ident("a subquery alias")?;
        Ok(TableRef::Subquery { subquery, alias })
    }

    /// Parses `[[AS] alias]`. A bare alias is unambiguous because every word
    /// that can follow one is a reserved keyword.
    fn parse_alias(&mut self, expected: &str) -> Result<Option<Ident>, ParseError> {
        let has_alias =
            self.eat_keyword(Keyword::As) || matches!(self.peek().kind, TokenKind::Ident { .. });
        if has_alias {
            self.parse_ident(expected).map(Some)
        } else {
            Ok(None)
        }
    }

    /// Consumes `[INNER] JOIN`, `(LEFT | RIGHT | FULL) [OUTER] JOIN` or
    /// `CROSS JOIN` if one is next. Returns `None`, consuming nothing, if no
    /// join starts here.
    fn parse_join_kind(&mut self) -> Result<Option<JoinKind>, ParseError> {
        let kind = match self.peek().kind {
            TokenKind::Keyword(Keyword::Join | Keyword::Inner) => JoinKind::Inner,
            TokenKind::Keyword(Keyword::Left) => JoinKind::Left,
            TokenKind::Keyword(Keyword::Right) => JoinKind::Right,
            TokenKind::Keyword(Keyword::Full) => JoinKind::Full,
            TokenKind::Keyword(Keyword::Cross) => JoinKind::Cross,
            _ => return Ok(None),
        };
        if !self.eat_keyword(Keyword::Join) {
            self.bump(); // INNER, LEFT, RIGHT, FULL or CROSS
            if matches!(kind, JoinKind::Left | JoinKind::Right | JoinKind::Full) {
                self.eat_keyword(Keyword::Outer);
            }
            self.expect_keyword(Keyword::Join)?;
        }
        Ok(Some(kind))
    }

    fn parse_order_by_item(&mut self, tallest: &mut usize) -> Result<OrderByItem, ParseError> {
        let expr = self.parse_expr(tallest)?;
        let order = if self.eat_keyword(Keyword::Desc) {
            SortOrder::Desc
        } else {
            self.eat_keyword(Keyword::Asc);
            SortOrder::Asc
        };
        Ok(OrderByItem { expr, order })
    }

    fn parse_ident(&mut self, expected: &str) -> Result<Ident, ParseError> {
        let token = self.bump();
        match token.kind {
            TokenKind::Ident { name, quoted } => Ok(ident(name, quoted, token.span)),
            _ => Err(self.unexpected(expected, &token)),
        }
    }

    /// Parses a complete expression, and raises `tallest` to its height if it
    /// is the tallest expression of the enclosing `SELECT` so far.
    fn parse_expr(&mut self, tallest: &mut usize) -> Result<Expr, ParseError> {
        let (expr, height) = self.parse_subexpr(0)?;
        *tallest = height.max(*tallest);
        Ok(self.boxes.unbox(expr))
    }

    /// Parses an expression made of operators that bind at least as tightly
    /// as `min_binding_power`. Returns it with the height of its tree.
    fn parse_subexpr(&mut self, min_binding_power: u8) -> Result<Parsed, ParseError> {
        self.descend()?;
        let parsed = self.parse_subexpr_at_depth(min_binding_power)?;
        self.expr_depth -= 1;
        Ok(parsed)
    }

    /// Takes one level from the `MAX_EXPR_DEPTH` budget, or fails if none is
    /// left. The caller gives the level back with `self.expr_depth -= 1` once
    /// it has parsed what it nests. Error paths skip that, which is harmless
    /// because the first error ends the whole parse.
    fn descend(&mut self) -> Result<(), ParseError> {
        if self.expr_depth == MAX_EXPR_DEPTH {
            return Err(ParseError::new(TOO_DEEP, self.peek().span));
        }
        self.expr_depth += 1;
        Ok(())
    }

    /// The Pratt loop: parse one operand, then keep folding in infix
    /// operators for as long as they bind tightly enough.
    fn parse_subexpr_at_depth(&mut self, min_binding_power: u8) -> Result<Parsed, ParseError> {
        let (mut left, mut height) = self.parse_prefix()?;
        loop {
            let next = &self.peek().kind;
            if let Some(power) = self.keyword_operator_power() {
                if power < min_binding_power {
                    break;
                }
                (left, height) = self.parse_keyword_operator(left, height)?;
            } else if let Some((infix, left_power, right_power)) = infix_binding_power(next) {
                if left_power < min_binding_power {
                    break;
                }
                let operator = self.bump().span;
                let right = self.parse_subexpr(right_power)?;
                (left, height) = join(&mut self.boxes, infix, (left, height), right, operator)?;
            } else {
                break;
            }
        }
        Ok((left, height))
    }

    /// The binding power of the operator the next tokens start, if it is not
    /// plain `expr op expr`: a keyword operator (`keyword_operator_power`), or
    /// a comparison followed by a quantifier, which has the comparison's left
    /// power. The quantified comparison goes through `parse_keyword_operator`,
    /// as the keyword operators do, so that the Pratt loop's frame, which is on
    /// the stack once a level of nesting, holds nothing more for it.
    fn keyword_operator_power(&self) -> Option<u8> {
        let next = &self.peek().kind;
        keyword_operator_power(next).or_else(|| {
            let (_, left_power) = comparison(next)?;
            self.quantifier_at(1).then_some(left_power)
        })
    }

    /// Whether a quantifier stands `offset` tokens ahead: the keyword `ALL`,
    /// or a bare `any` or `some`, in any ASCII case, with `(` after it.
    /// Neither word is reserved: before anything but `(`, or quoted, it is a
    /// name, and anywhere but after a comparison too.
    fn quantifier_at(&self, offset: usize) -> bool {
        *self.peek_at(offset) == TokenKind::Keyword(Keyword::All)
            || (self.word_at(offset, "ANY") || self.word_at(offset, "SOME"))
                && *self.peek_at(offset + 1) == TokenKind::LParen
    }

    /// Parses `op quantifier (subquery)` after `left`, the next token the
    /// comparison `op` and a quantifier after it, as
    /// [`Self::keyword_operator_power`] has found. The node stands where the
    /// comparison would, with the same left operand, so it has the
    /// comparison's precedence. `SOME` is `ANY`.
    fn parse_quantified(
        &mut self,
        left: Box<Expr>,
        left_height: usize,
    ) -> Result<Parsed, ParseError> {
        let operator = self.bump();
        let Some((op, _)) = comparison(&operator.kind) else {
            unreachable!("a quantifier follows a comparison");
        };
        let operator = operator.span;
        let quantifier = if self.eat_keyword(Keyword::All) {
            Quantifier::All
        } else {
            self.bump(); // ANY or SOME
            Quantifier::Any
        };
        let open = self.expect(&TokenKind::LParen, "`(`")?;
        let (subquery, subquery_height, close) = self.parse_subquery(open.span)?;
        let height = node_height(left_height.max(subquery_height), operator)?;
        let span = Span::new(left.span.start, close.end);
        let kind = ExprKind::Quantified {
            left,
            op,
            quantifier,
            subquery,
        };
        Ok((self.boxes.node(kind, span), height))
    }

    /// Parses a keyword operator and whatever it takes, after its left
    /// operand `expr`. The next token is one `keyword_operator_power` accepts.
    fn parse_keyword_operator(
        &mut self,
        expr: Box<Expr>,
        expr_height: usize,
    ) -> Result<Parsed, ParseError> {
        if comparison(&self.peek().kind).is_some() {
            return self.parse_quantified(expr, expr_height);
        }
        if self.at_keyword(Keyword::Is) {
            return self.parse_is(expr, expr_height);
        }
        if self.at_keyword(Keyword::Collate) {
            return self.parse_collate(expr, expr_height);
        }
        if self.at_keyword(Keyword::Isnull) || self.at_keyword(Keyword::Notnull) {
            return self.parse_null_test(expr, expr_height);
        }
        let negated = self.eat_keyword(Keyword::Not);
        let operator = self.bump();
        match operator.kind {
            TokenKind::Keyword(Keyword::In) => {
                self.parse_in(expr, expr_height, negated, operator.span)
            }
            TokenKind::Keyword(Keyword::Like) => {
                self.parse_like(expr, expr_height, negated, operator.span)
            }
            TokenKind::Keyword(Keyword::Regexp) => {
                self.parse_regexp(expr, expr_height, negated, operator.span)
            }
            TokenKind::Keyword(Keyword::Between) => {
                self.parse_between(expr, expr_height, negated, operator.span)
            }
            _ => Err(self.unexpected("`IN`, `LIKE`, `REGEXP` or `BETWEEN`", &operator)),
        }
    }

    /// Parses `IS [NOT] NULL`, `IS [NOT] TRUE` or `IS [NOT] FALSE` after its
    /// operand `expr`.
    ///
    /// In SQLite `IS` is a binary operator on the level of `=`, so what
    /// follows it is an operand: `a IS TRUE < b` means `a IS (TRUE < b)`.
    /// This parser has no general `IS`, so it reads the operand the same way
    /// and then accepts it only if it is exactly `NULL`, `TRUE` or `FALSE`.
    /// That rejects `a IS TRUE < b` instead of grouping it differently.
    fn parse_is(&mut self, expr: Box<Expr>, expr_height: usize) -> Result<Parsed, ParseError> {
        let is = self.expect_keyword(Keyword::Is)?;
        let negated = self.eat_keyword(Keyword::Not);
        let (test, _) = self.parse_subexpr(EQUALITY_OPERAND_POWER)?;
        let start = expr.span.start;
        let kind = match test.kind {
            ExprKind::Null => ExprKind::IsNull { expr, negated },
            ExprKind::Boolean(value) => ExprKind::IsBoolean {
                expr,
                value,
                negated,
            },
            _ => {
                let found = &self.src[test.span.start..test.span.end];
                let message = format!("expected `NULL`, `TRUE` or `FALSE`, found `{found}`");
                return Err(ParseError::new(message, test.span));
            }
        };
        let height = node_height(expr_height, is.span)?;
        let span = Span::new(start, test.span.end);
        Ok((self.boxes.node(kind, span), height))
    }

    /// Parses the postfix `ISNULL` or `NOTNULL` after its operand `expr`.
    /// They are SQLite's one-word spellings of `IS NULL` and `IS NOT NULL`
    /// and build the same node.
    fn parse_null_test(
        &mut self,
        expr: Box<Expr>,
        expr_height: usize,
    ) -> Result<Parsed, ParseError> {
        let operator = self.bump();
        let negated = operator.kind == TokenKind::Keyword(Keyword::Notnull);
        let height = node_height(expr_height, operator.span)?;
        let span = Span::new(expr.span.start, operator.span.end);
        let kind = ExprKind::IsNull { expr, negated };
        Ok((self.boxes.node(kind, span), height))
    }

    /// Parses `COLLATE name` after its operand `expr`.
    fn parse_collate(&mut self, expr: Box<Expr>, expr_height: usize) -> Result<Parsed, ParseError> {
        let collate = self.expect_keyword(Keyword::Collate)?;
        let collation = self.parse_ident("a collation name")?;
        let height = node_height(expr_height, collate.span)?;
        let span = Span::new(expr.span.start, collation.span.end);
        let kind = ExprKind::Collate { expr, collation };
        Ok((self.boxes.node(kind, span), height))
    }

    /// Parses `pattern [ESCAPE escape]` after `expr [NOT] LIKE`.
    fn parse_like(
        &mut self,
        expr: Box<Expr>,
        expr_height: usize,
        negated: bool,
        operator: Span,
    ) -> Result<Parsed, ParseError> {
        let (pattern, pattern_height) = self.parse_subexpr(EQUALITY_OPERAND_POWER)?;
        let mut tallest = expr_height.max(pattern_height);
        let mut end = pattern.span.end;
        let mut escape = None;
        if self.eat_keyword(Keyword::Escape) {
            let (operand, operand_height) = self.parse_subexpr(EQUALITY_OPERAND_POWER)?;
            tallest = tallest.max(operand_height);
            end = operand.span.end;
            escape = Some(operand);
        }
        let height = node_height(tallest, operator)?;
        let span = Span::new(expr.span.start, end);
        let kind = ExprKind::Like {
            expr,
            pattern,
            escape,
            negated,
        };
        Ok((self.boxes.node(kind, span), height))
    }

    /// Parses `pattern` after `expr [NOT] REGEXP`.
    fn parse_regexp(
        &mut self,
        expr: Box<Expr>,
        expr_height: usize,
        negated: bool,
        operator: Span,
    ) -> Result<Parsed, ParseError> {
        let (pattern, pattern_height) = self.parse_subexpr(EQUALITY_OPERAND_POWER)?;
        let height = node_height(expr_height.max(pattern_height), operator)?;
        let span = Span::new(expr.span.start, pattern.span.end);
        let kind = ExprKind::Regexp {
            expr,
            pattern,
            negated,
        };
        Ok((self.boxes.node(kind, span), height))
    }

    /// Parses `low AND high` after `expr [NOT] BETWEEN`.
    fn parse_between(
        &mut self,
        expr: Box<Expr>,
        expr_height: usize,
        negated: bool,
        operator: Span,
    ) -> Result<Parsed, ParseError> {
        let (low, low_height) = self.parse_subexpr(BETWEEN_LOW_POWER)?;
        self.expect_keyword(Keyword::And)?;
        let (high, high_height) = self.parse_subexpr(EQUALITY_OPERAND_POWER)?;
        let tallest = expr_height.max(low_height).max(high_height);
        let height = node_height(tallest, operator)?;
        let span = Span::new(expr.span.start, high.span.end);
        let kind = ExprKind::Between {
            expr,
            low,
            high,
            negated,
        };
        Ok((self.boxes.node(kind, span), height))
    }

    /// Parses `(list)` or `(subquery)` after `expr [NOT] IN`.
    fn parse_in(
        &mut self,
        expr: Box<Expr>,
        expr_height: usize,
        negated: bool,
        operator: Span,
    ) -> Result<Parsed, ParseError> {
        let open = self.expect(&TokenKind::LParen, "`(`")?;
        let start = expr.span.start;
        let (kind, right_height, close) = if self.at_keyword(Keyword::Select) {
            let (subquery, height, close) = self.parse_subquery(open.span)?;
            let kind = ExprKind::InSubquery {
                expr,
                subquery,
                negated,
            };
            (kind, height, close)
        } else {
            // The list may be empty: `a IN ()`.
            let (list, height) = if self.peek().kind == TokenKind::RParen {
                (Vec::new(), 0)
            } else {
                self.parse_expr_list()?
            };
            let close = self.expect(&TokenKind::RParen, "`)`")?;
            // As in SQLite, a list that is nothing but one subquery, as in
            // `IN ((SELECT ...))`, is that subquery and not a one-value
            // list. The scalar subquery node goes, and its level with it.
            match sole_subquery(list) {
                Ok(subquery) => {
                    let kind = ExprKind::InSubquery {
                        expr,
                        subquery,
                        negated,
                    };
                    (kind, height - 1, close.span)
                }
                Err(list) => {
                    let kind = ExprKind::InList {
                        expr,
                        list,
                        negated,
                    };
                    (kind, height, close.span)
                }
            }
        };
        let height = node_height(expr_height.max(right_height), operator)?;
        let span = Span::new(start, close.end);
        Ok((self.boxes.node(kind, span), height))
    }

    /// Parses one or more comma-separated expressions. Returns them with the
    /// height of the tallest.
    fn parse_expr_list(&mut self) -> Result<(Vec<Expr>, usize), ParseError> {
        // These lists nest (`f(g(h(x)))`), and a level of function call uses
        // about twice the stack of a level of parentheses. So the list takes
        // a level of its own, on top of the one each element takes, and it is
        // a plain loop to avoid the extra frames of `parse_list`.
        self.descend()?;
        let mut list = Vec::new();
        let mut tallest = 0;
        loop {
            let (expr, height) = self.parse_subexpr(0)?;
            tallest = height.max(tallest);
            list.push(self.boxes.unbox(expr));
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        self.expr_depth -= 1;
        Ok((list, tallest))
    }

    /// Parses `SELECT ...)` after the opening parenthesis at `open`. Returns
    /// the query, the height of its tallest expression and the span of the
    /// closing parenthesis.
    ///
    /// Every kind of subquery is parsed here, which is what makes
    /// `MAX_SUBQUERY_DEPTH` apply to all of them. Each also takes
    /// `SUBQUERY_DEPTH_COST` levels of expression depth. That makes
    /// subqueries in `FROM`, which nest without passing through an
    /// expression, draw on that budget, and it leaves less room for deep
    /// expressions inside deeply nested subqueries.
    fn parse_subquery(&mut self, open: Span) -> Result<(Box<Query>, usize, Span), ParseError> {
        if self.subquery_depth == MAX_SUBQUERY_DEPTH {
            return Err(ParseError::new(SUBQUERIES_TOO_DEEP, open));
        }
        for _ in 0..SUBQUERY_DEPTH_COST {
            self.descend()?;
        }
        self.subquery_depth += 1;
        let (query, height) = self.parse_query()?;
        self.subquery_depth -= 1;
        self.expr_depth -= SUBQUERY_DEPTH_COST;
        let close = self.expect(&TokenKind::RParen, "`)`")?;
        Ok((query, height, close.span))
    }

    /// Parses a subquery after the parenthesis at `open` and wraps it in the
    /// node that `kind` builds. `start` is where that node's source begins.
    fn parse_subquery_expr(
        &mut self,
        start: Span,
        open: Span,
        kind: fn(Box<Query>) -> ExprKind,
    ) -> Result<Parsed, ParseError> {
        let (subquery, subquery_height, close) = self.parse_subquery(open)?;
        let height = node_height(subquery_height, start)?;
        let span = Span::new(start.start, close.end);
        let kind = kind(subquery);
        Ok((self.boxes.node(kind, span), height))
    }

    /// Parses what can start an expression: a literal, a column, a function
    /// call, a parenthesised expression or subquery, `CAST`, `EXISTS` or a
    /// prefix operator with its operand. Returns it with the height of its
    /// tree.
    ///
    /// This function is on the stack once per level of nesting, and in a
    /// debug build every arm adds to its frame. Keep new arms to one call.
    fn parse_prefix(&mut self) -> Result<Parsed, ParseError> {
        let token = self.bump();
        match token.kind {
            TokenKind::Integer(value) => Ok(self.boxes.leaf(ExprKind::Integer(value), token.span)),
            TokenKind::IntegerMinMagnitude => Err(self.integer_out_of_range(token.span)),
            TokenKind::Decimal(value) => Ok(self.boxes.leaf(ExprKind::Decimal(value), token.span)),
            TokenKind::String(value) => Ok(self.boxes.leaf(ExprKind::String(value), token.span)),
            TokenKind::Blob(value) => Ok(self.boxes.leaf(ExprKind::Blob(value), token.span)),
            TokenKind::Parameter(parameter) => {
                Ok(self.boxes.leaf(ExprKind::Parameter(parameter), token.span))
            }
            TokenKind::Keyword(Keyword::Null) => Ok(self.boxes.leaf(ExprKind::Null, token.span)),
            TokenKind::Keyword(Keyword::True) => {
                Ok(self.boxes.leaf(ExprKind::Boolean(true), token.span))
            }
            TokenKind::Keyword(Keyword::False) => {
                Ok(self.boxes.leaf(ExprKind::Boolean(false), token.span))
            }
            TokenKind::Keyword(Keyword::Cast) => self.parse_cast(token.span),
            TokenKind::Ident { name, quoted } => self.parse_name(ident(name, quoted, token.span)),
            TokenKind::LParen if self.at_keyword(Keyword::Select) => {
                self.parse_subquery_expr(token.span, token.span, ExprKind::Subquery)
            }
            TokenKind::LParen => {
                let (mut inner, height) = self.parse_subexpr(0)?;
                if self.peek().kind == TokenKind::Comma {
                    return self.parse_row(token.span, inner, height);
                }
                let close = self.expect(&TokenKind::RParen, "`)`")?;
                inner.span = Span::new(token.span.start, close.span.end);
                Ok((inner, height))
            }
            TokenKind::Keyword(Keyword::Exists) => {
                let open = self.expect(&TokenKind::LParen, "`(`")?;
                self.parse_subquery_expr(token.span, open.span, ExprKind::Exists)
            }
            TokenKind::Minus => self.parse_unary(UnaryOp::Negate, NEGATE_BINDING_POWER, token.span),
            TokenKind::Keyword(Keyword::Not) => {
                self.parse_unary(UnaryOp::Not, NOT_BINDING_POWER, token.span)
            }
            _ => Err(self.unexpected("an expression", &token)),
        }
    }

    /// Parses the rest of a row value, `, expr, ...)`, after `(` at `open` and its first
    /// element `first`, of height `first_height`: the next token is a comma.
    ///
    /// The row takes a level of `MAX_EXPR_DEPTH` (`descend`) beside the level each
    /// later element takes, as an argument list does, so that rows nested through their
    /// later elements stop at 31; the first element was parsed before the comma said
    /// it was a row, at the level of plain parentheses. The row is one taller than its
    /// tallest element, the `(` blamed. Apart from `parse_prefix`, whose `(` arm hands
    /// on with one plain `return`, so that its frame, on the stack once a level of
    /// nesting, holds nothing more for it.
    fn parse_row(
        &mut self,
        open: Span,
        first: Box<Expr>,
        first_height: usize,
    ) -> Result<Parsed, ParseError> {
        self.descend()?;
        let mut tallest = first_height;
        let mut elements = vec![self.boxes.unbox(first)];
        while self.eat(&TokenKind::Comma) {
            let (expr, height) = self.parse_subexpr(0)?;
            tallest = height.max(tallest);
            elements.push(self.boxes.unbox(expr));
        }
        let close = self.expect(&TokenKind::RParen, "`,` or `)`")?;
        self.expr_depth -= 1;
        let height = node_height(tallest, open)?;
        let span = Span::new(open.start, close.span.end);
        Ok((self.boxes.node(ExprKind::Row(elements), span), height))
    }

    /// Parses `(expr AS type)` after the `CAST` keyword at `cast`.
    fn parse_cast(&mut self, cast: Span) -> Result<Parsed, ParseError> {
        self.expect(&TokenKind::LParen, "`(`")?;
        let (expr, expr_height) = self.parse_subexpr(0)?;
        self.expect_keyword(Keyword::As)?;
        let data_type = self.parse_data_type()?;
        let close = self.expect(&TokenKind::RParen, "`)`")?;
        let height = node_height(expr_height, cast)?;
        let span = Span::new(cast.start, close.span.end);
        let kind = ExprKind::Cast { expr, data_type };
        Ok((self.boxes.node(kind, span), height))
    }

    /// Parses a type name. Type names are not reserved words, so that `text`
    /// and the like stay usable as column names; they are identifiers that
    /// are only given a meaning here. A quoted word is a name, never a type
    /// name, so `"INTEGER"` is refused.
    fn parse_data_type(&mut self) -> Result<DataType, ParseError> {
        const TYPES: [(&str, DataType); 5] = [
            ("INTEGER", DataType::Integer),
            ("REAL", DataType::Real),
            ("TEXT", DataType::Text),
            ("BLOB", DataType::Blob),
            ("BOOLEAN", DataType::Boolean),
        ];
        let token = self.bump();
        if let TokenKind::Ident {
            name,
            quoted: false,
        } = &token.kind
        {
            let found = TYPES
                .iter()
                .find(|(text, _)| name.eq_ignore_ascii_case(text));
            if let Some(&(_, data_type)) = found {
                return Ok(data_type);
            }
        }
        Err(self.unexpected("`INTEGER`, `REAL`, `TEXT`, `BLOB` or `BOOLEAN`", &token))
    }

    /// Parses the rest of an expression that starts with the identifier
    /// `first`: `(args)` if it is a function name, `.name` if it is a table
    /// qualifier, or nothing if it is a column on its own. A column's table
    /// takes no schema: `s.t.c` is an error, and a table read as `FROM s.t`
    /// is `t` here. A third name in `ExprKind::Column` would add 40 bytes to
    /// every `Expr`.
    fn parse_name(&mut self, first: Ident) -> Result<Parsed, ParseError> {
        if self.peek().kind == TokenKind::LParen {
            return self.parse_function_call(first);
        }
        if !self.eat(&TokenKind::Dot) {
            let span = first.span;
            let kind = ExprKind::Column {
                table: None,
                name: first,
            };
            return Ok(self.boxes.leaf(kind, span));
        }
        let name = self.parse_ident("a column name")?;
        let span = Span::new(first.span.start, name.span.end);
        let kind = ExprKind::Column {
            table: Some(first),
            name,
        };
        Ok(self.boxes.leaf(kind, span))
    }

    /// Parses `(*)`, `()` or `([DISTINCT] expr, ...)` after the function name
    /// `name`.
    fn parse_function_call(&mut self, name: Ident) -> Result<Parsed, ParseError> {
        self.bump(); // `(`
        // `DISTINCT` must be followed by at least one expression.
        let distinct = self.eat_keyword(Keyword::Distinct);
        let (args, args_height) = if !distinct && self.eat(&TokenKind::Star) {
            (FunctionArgs::Wildcard, 0)
        } else if !distinct && self.peek().kind == TokenKind::RParen {
            (FunctionArgs::List(Vec::new()), 0)
        } else {
            let (list, height) = self.parse_expr_list()?;
            (FunctionArgs::List(list), height)
        };
        let close = self.expect(&TokenKind::RParen, "`)`")?;
        let height = node_height(args_height, name.span)?;
        let span = Span::new(name.span.start, close.span.end);
        let kind = ExprKind::Function {
            name,
            distinct,
            args,
        };
        Ok((self.boxes.node(kind, span), height))
    }

    fn parse_unary(
        &mut self,
        op: UnaryOp,
        binding_power: u8,
        op_span: Span,
    ) -> Result<Parsed, ParseError> {
        // `-9223372036854775808` is the smallest `i64`, but its digits alone
        // are one too large to be an integer. So the two tokens together are
        // one literal, which is the only negative literal there is.
        if op == UnaryOp::Negate && self.peek().kind == TokenKind::IntegerMinMagnitude {
            let span = Span::new(op_span.start, self.bump().span.end);
            return Ok(self.boxes.leaf(ExprKind::Integer(i64::MIN), span));
        }
        let (operand, operand_height) = self.parse_subexpr(binding_power)?;
        let height = node_height(operand_height, op_span)?;
        let span = Span::new(op_span.start, operand.span.end);
        let kind = ExprKind::Unary { op, operand };
        Ok((self.boxes.node(kind, span), height))
    }

    fn peek(&self) -> &Token {
        &self.tokens[self.pos]
    }

    /// The kind of the token `offset` places ahead, or `Eof` past the end.
    fn peek_at(&self, offset: usize) -> &TokenKind {
        let index = (self.pos + offset).min(self.tokens.len() - 1);
        &self.tokens[index].kind
    }

    fn at_keyword(&self, keyword: Keyword) -> bool {
        self.peek().kind == TokenKind::Keyword(keyword)
    }

    /// Whether the next token is the contextual word `word`: an unreserved
    /// word that has a meaning in one position of the grammar (`OFFSET`,
    /// `IF`, `KEY` and the like). It must be written bare, in any ASCII case;
    /// quoted, it is a name. `word` is given in upper case.
    fn at_word(&self, word: &str) -> bool {
        self.word_at(0, word)
    }

    /// Whether the token `offset` places ahead is the contextual word `word`,
    /// as [`Self::at_word`] tests the next.
    fn word_at(&self, offset: usize, word: &str) -> bool {
        matches!(
            self.peek_at(offset),
            TokenKind::Ident { name, quoted: false } if name.eq_ignore_ascii_case(word)
        )
    }

    /// Consumes the contextual word `word` if it is next.
    fn eat_word(&mut self, word: &str) -> bool {
        let found = self.at_word(word);
        if found {
            self.bump();
        }
        found
    }

    /// Consumes the contextual word `word`, which must be next.
    fn expect_word(&mut self, word: &str) -> Result<Token, ParseError> {
        if self.at_word(word) {
            return Ok(self.bump());
        }
        let token = self.bump();
        Err(self.unexpected(&format!("`{word}`"), &token))
    }

    /// The end of the last token consumed. `bump` moves a token's kind out
    /// but leaves its span, so the span behind `pos` can still be read.
    fn last_end(&self) -> usize {
        self.tokens[self.pos.saturating_sub(1)].span.end
    }

    /// Returns the current token and moves past it. The final `Eof` token is
    /// never moved past, so `peek` is always in bounds.
    fn bump(&mut self) -> Token {
        let token = &mut self.tokens[self.pos];
        if token.kind == TokenKind::Eof {
            return token.clone();
        }
        self.pos += 1;
        // Tokens behind `pos` are never read again, so the kind can be moved
        // out rather than cloned, which saves copying every name and string.
        let kind = std::mem::replace(&mut token.kind, TokenKind::Eof);
        Token {
            kind,
            span: token.span,
        }
    }

    /// Consumes the current token if it is `kind`.
    fn eat(&mut self, kind: &TokenKind) -> bool {
        let found = self.peek().kind == *kind;
        if found {
            self.bump();
        }
        found
    }

    fn eat_keyword(&mut self, keyword: Keyword) -> bool {
        self.eat(&TokenKind::Keyword(keyword))
    }

    /// Consumes the current token, which must be `kind`. `expected` names it
    /// in the error message otherwise.
    fn expect(&mut self, kind: &TokenKind, expected: &str) -> Result<Token, ParseError> {
        let token = self.bump();
        if token.kind == *kind {
            Ok(token)
        } else {
            Err(self.unexpected(expected, &token))
        }
    }

    fn expect_keyword(&mut self, keyword: Keyword) -> Result<Token, ParseError> {
        let token = self.bump();
        if token.kind == TokenKind::Keyword(keyword) {
            Ok(token)
        } else {
            // Formatted only on failure: this runs for every SELECT, FROM, BY...
            let expected = format!("`{}`", keyword.as_str());
            Err(self.unexpected(&expected, &token))
        }
    }

    /// The error for the digits `9223372036854775808` at `span` when no
    /// unary minus comes directly before them. It reads the same as the
    /// lexer's error for a larger literal.
    fn integer_out_of_range(&self, span: Span) -> ParseError {
        let text = &self.src[span.start..span.end];
        ParseError::new(format!("integer literal `{text}` is out of range"), span)
    }

    fn unexpected(&self, expected: &str, found: &Token) -> ParseError {
        let found_text = match found.kind {
            TokenKind::Eof => "end of input".to_string(),
            _ => format!("`{}`", &self.src[found.span.start..found.span.end]),
        };
        ParseError::new(
            format!("expected {expected}, found {found_text}"),
            found.span,
        )
    }
}
