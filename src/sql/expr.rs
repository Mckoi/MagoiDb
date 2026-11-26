//! Expressions (`docs/sql-expressions-plan.md`, sections 4 to 9, and
//! `docs/sql-functions-plan.md`): an expression of a statement bound to a source's
//! columns and given a type when the plan is made ([`bind`]), then evaluated for each
//! row ([`eval`]). A call of a function names one of the table of functions ([`func`]),
//! run by [`text`]; `LIKE` reads its pattern and matches by a collation ([`like`]). A
//! call of an aggregate (`docs/sql-aggregates-plan.md`) is bound to a position after the
//! source's columns, in the group row an aggregate query's later expressions read, and
//! computed for each group by its state ([`aggregate`]): [`Bound`] has no variant for it,
//! and the evaluator does not know it.
//!
//! - **Types are strict and settled when the plan is made.** Every expression has one
//!   of the five types of `tables`, or is an untyped NULL. Nothing converts by itself;
//!   `CAST` is the one conversion ([`cast`]), and an INTEGER against a REAL the one
//!   comparison of two types.
//! - **A comparison is the index's order**, by `tables::Collations::compare`; an
//!   INTEGER against a REAL is compared exactly, as numbers.
//! - **NULL is three-valued**, and `WHERE` keeps a row only when its value is TRUE.
//! - **An error is raised only if the operand that fails is evaluated.** The operands
//!   are evaluated from left to right, and `AND`, `OR`, `BETWEEN`, `IN` and `coalesce`
//!   stop when their result is decided. Constants are folded when the plan is made, and one that
//!   fails is left to fail when a row reaches it, so folding cannot be seen.
//!
//! **Adding a form of expression**: an arm of [`bind::Binder::bind`]'s `match` that
//! names a function of the binder, which binds the operands from left to right and
//! checks each type as soon as it is known; a [`Bound`] variant, with its span if it
//! can fail; an arm of [`eval::eval`]'s `match` that names a function; the form in the
//! walk for unsupported forms if it is refused instead; its rows in the client guide's
//! section on expressions; script files in `sqltests/`; and its deepest form in the
//! depth test, run on the smaller stacks as `.claude/rules/sql.md` says.

pub(super) mod aggregate;
pub(super) mod bind;
pub(super) mod cast;
pub(super) mod eval;
pub(super) mod func;
pub(super) mod like;
pub(super) mod text;

use sqlparse::Span;
use sqlparse::ast::LogicalOp;

use crate::model::tables::{Type, Value};
use crate::sql::Error;
use func::Function;
use like::Pattern;

/// What the binder and the evaluator give: their error is boxed, since an `Error` is
/// 112 bytes and a result of each is held in a frame at every level of an expression.
pub(super) type Fails<T> = Result<T, Box<Error>>;

/// An expression bound to a source: every column a position in the source's row,
/// every parameter its value, every comparison knowing how it compares. Its type is
/// not stored: the binder returns it beside the bound expression.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Bound {
    /// A value: a literal, a parameter, or a constant folded.
    Const(Value),
    /// The value of the source's column at this position in its row.
    Column(usize),
    Not(Box<Bound>),
    /// Unary `-`.
    Negate {
        operand: Box<Bound>,
        span: Span,
    },
    /// `AND` or `OR`, flat, as the parser gives it.
    Logical {
        op: LogicalOp,
        operands: Vec<Bound>,
    },
    Compare {
        op: CompareOp,
        left: Box<Bound>,
        right: Box<Bound>,
        by: By,
        span: Span,
    },
    /// `operand [NOT] BETWEEN low AND high`, which is `operand >= low AND operand <=
    /// high`, the operand evaluated once; `by` for the low bound and the high.
    Between {
        operand: Box<Bound>,
        low: Box<Bound>,
        high: Box<Bound>,
        negated: bool,
        by: Box<[By; 2]>,
        span: Span,
    },
    /// `operand [NOT] IN (list)`, each element with how it compares with the operand.
    In {
        operand: Box<Bound>,
        list: Vec<(Bound, By)>,
        negated: bool,
        span: Span,
    },
    IsNull {
        operand: Box<Bound>,
        negated: bool,
    },
    /// `operand IS [NOT] TRUE` or `FALSE`, `value` saying which.
    IsBoolean {
        operand: Box<Bound>,
        value: bool,
        negated: bool,
    },
    Arithmetic {
        op: ArithmeticOp,
        left: Box<Bound>,
        right: Box<Bound>,
        span: Span,
    },
    Cast {
        operand: Box<Bound>,
        to: Type,
        span: Span,
    },
    /// A call of a scalar function, its arguments in the order written; `by` is how
    /// `nullif` compares its two, and `None` for every other function.
    Call {
        function: Function,
        args: Vec<Bound>,
        by: Option<Box<By>>,
        span: Span,
    },
    /// `value [NOT] LIKE pattern [ESCAPE escape]`, compared by the collation of this
    /// stored name; the pattern read when the plan was made if it could be.
    Like {
        value: Box<Bound>,
        pattern: Box<Pattern>,
        negated: bool,
        collation: String,
        span: Span,
    },
    /// The captured value of this number, of the query being run
    /// (`docs/sql-subqueries-plan.md`, section 6): a name of a query around it.
    Outer(usize),
    /// `(subquery)` as a value: its one column's value for its one row, NULL for none.
    Scalar(Box<Subquery>),
    /// `EXISTS (subquery)`: whether it gives a row.
    Exists(Box<Subquery>),
    /// `operand [NOT] IN (subquery)`, each value of the subquery's one column compared
    /// with the operand by `by`.
    InSubquery {
        operand: Box<Bound>,
        subquery: Box<Subquery>,
        by: By,
        negated: bool,
        span: Span,
    },
    /// `operand op ANY (subquery)` or `operand op ALL (subquery)`
    /// (`docs/sql-quantified-plan.md`). Never `= ANY` or `<> ALL`, which are
    /// `InSubquery`. Two boxes, so that the derived traits of `Bound`, which recurse once
    /// a level of an expression, hold two slots for it, and go down the operand as they go
    /// down an `IN`'s: the rest is boxed whole, out of that recursion.
    Quantified {
        operand: Box<Bound>,
        rest: Box<Quantified>,
    },
}

/// A quantified comparison's parts but its operand: each value of the subquery's one
/// column compared with the operand by `by`, `op` one of the six, `all` for `ALL` and else
/// `ANY`. The subquery is boxed, so that this is small to copy.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Quantified {
    pub(super) op: CompareOp,
    pub(super) all: bool,
    pub(super) subquery: Box<Subquery>,
    pub(super) by: By,
    pub(super) span: Span,
}

/// A subquery of an expression (`docs/sql-subqueries-plan.md`, sections 6 and 15): its
/// plan, and what it takes from the query around it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Subquery {
    /// Its number among the statement's subqueries: what a result kept is kept by.
    pub(super) id: usize,
    /// A `Node::Query` or a `Node::Join`, its expressions reading the values captured
    /// as `Bound::Outer`.
    pub(super) node: crate::sql::plan::Node,
    /// Where each captured value comes from, in the order first named: none for an
    /// uncorrelated subquery.
    pub(super) captures: Vec<Capture>,
    /// The form's span: a scalar's and an `EXISTS`'s, or the whole `IN`'s or quantified
    /// comparison's.
    pub(super) span: Span,
}

impl Subquery {
    /// Whether it names a column of a query around it: then it is run each time it is
    /// evaluated, and nothing of it is kept.
    pub(super) fn is_correlated(&self) -> bool {
        !self.captures.is_empty()
    }
}

/// Where a captured value comes from, in the query around the subquery.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Capture {
    /// The column at this position of its row.
    Column(usize),
    /// Its own captured value of this number: a name of a query further out.
    Outer(usize),
    /// An alias of its own: the item's bound value, evaluated for its row when the
    /// subquery is run.
    Alias(Bound),
}

/// How a comparison compares.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum By {
    /// Two values of one type, as an index of `tables` orders them, TEXT by the
    /// collation of this stored name (`None` for the other types).
    Index(Option<String>),
    /// An INTEGER and a REAL, exactly, as numbers.
    Numbers,
}

/// The six comparisons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CompareOp {
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
}

/// The four operators of arithmetic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ArithmeticOp {
    Add,
    Subtract,
    Multiply,
    Divide,
}

impl Bound {
    /// Whether it names no column of the source: a constant, which the binder folds
    /// when it evaluates.
    pub(super) fn is_const(&self) -> bool {
        matches!(self, Bound::Const(_))
    }

    /// The positions of the columns it reads, each once, in no promised order
    /// (`docs/sql-joins-plan.md`, section 5): a walk with a list of its own, which does
    /// not recurse. A subquery reads the columns it captures, an alias's value's among
    /// them (`docs/sql-subqueries-plan.md`, section 6), and not those of its own rows.
    pub(super) fn columns(&self) -> Vec<usize> {
        let mut found = Vec::new();
        let mut stack = vec![self];
        while let Some(bound) = stack.pop() {
            if let Bound::Column(c) = bound
                && !found.contains(c)
            {
                found.push(*c);
            }
            for capture in bound.captures() {
                match capture {
                    Capture::Column(c) => {
                        if !found.contains(c) {
                            found.push(*c);
                        }
                    }
                    Capture::Outer(_) => {}
                    Capture::Alias(value) => stack.push(value),
                }
            }
            bound.operands(&mut stack);
        }
        found
    }

    /// Whether it reads a value captured from a query around the one it is bound in: a
    /// `Bound::Outer`, a subquery that captures one, or an alias's value that does.
    pub(super) fn reads_outer(&self) -> bool {
        let mut stack = vec![self];
        while let Some(bound) = stack.pop() {
            if let Bound::Outer(_) = bound {
                return true;
            }
            for capture in bound.captures() {
                match capture {
                    Capture::Column(_) => {}
                    Capture::Outer(_) => return true,
                    Capture::Alias(value) => stack.push(value),
                }
            }
            bound.operands(&mut stack);
        }
        false
    }

    /// The captures of its subquery, if it is one: none for any other form.
    fn captures(&self) -> &[Capture] {
        match self {
            Bound::Scalar(subquery)
            | Bound::Exists(subquery)
            | Bound::InSubquery { subquery, .. } => &subquery.captures,
            Bound::Quantified { rest, .. } => &rest.subquery.captures,
            _ => &[],
        }
    }

    /// Pushes its operands, the expressions of its own row it evaluates: not a
    /// subquery's own expressions, nor its captures.
    fn operands<'a>(&'a self, stack: &mut Vec<&'a Bound>) {
        match self {
            Bound::Const(_)
            | Bound::Column(_)
            | Bound::Outer(_)
            | Bound::Scalar(_)
            | Bound::Exists(_) => {}
            Bound::Not(operand)
            | Bound::Negate { operand, .. }
            | Bound::IsNull { operand, .. }
            | Bound::IsBoolean { operand, .. }
            | Bound::Cast { operand, .. }
            | Bound::InSubquery { operand, .. }
            | Bound::Quantified { operand, .. } => stack.push(operand),
            Bound::Logical { operands, .. } => stack.extend(operands),
            Bound::Compare { left, right, .. } | Bound::Arithmetic { left, right, .. } => {
                stack.push(left);
                stack.push(right);
            }
            Bound::Between {
                operand, low, high, ..
            } => stack.extend([&**operand, &**low, &**high]),
            Bound::In { operand, list, .. } => {
                stack.push(operand);
                stack.extend(list.iter().map(|(e, _)| e));
            }
            Bound::Call { args, .. } => stack.extend(args),
            Bound::Like { value, pattern, .. } => {
                stack.push(value);
                if let Pattern::Operands { pattern, escape } = &**pattern {
                    stack.push(pattern);
                    if let Some(escape) = escape {
                        stack.push(escape);
                    }
                }
            }
        }
    }
}
