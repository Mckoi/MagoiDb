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
//! walk for unsupported forms if it is refused instead; its text in `explain.rs` (an arm
//! of `form`, and its power in `level`, so that it is put in parentheses where the
//! dialect's precedence needs them), and its row in `explain_round`'s generator, which
//! is `model`'s; its rows in the client guide's section on expressions; script files in
//! `sqltests/`; and its deepest form in the depth test, run on the smaller stacks as
//! `.claude/rules/sql.md` says.

pub(super) mod aggregate;
pub(super) mod bind;
pub(super) mod cast;
pub(super) mod eval;
pub(super) mod func;
pub(super) mod like;
pub(super) mod list;
pub(super) mod text;

use std::sync::Arc;

use sqlparse::Span;
use sqlparse::ast::LogicalOp;

use crate::model::tables::{Type, Value};
use crate::sql::Error;
use crate::sql::plan::block::Blocks;
use func::Function;
use like::Pattern;
use list::List;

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
    /// `operand [NOT] IN (list)`, each element with how it compares with the operand, and
    /// what a list of constants is searched by (`docs/sql-in-list-plan.md`). Boxed, so that a
    /// `Bound` stays 64 bytes.
    In {
        operand: Box<Bound>,
        list: Box<List>,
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
    /// A form over row values that is not an `AND` or an `OR` of its pairs
    /// (`docs/sql-row-values-plan.md`, section 11): boxed whole, so that the derived traits
    /// of `Bound` hold one slot for it.
    Row(Box<RowForm>),
}

/// A form over row values (`docs/sql-row-values-plan.md`, sections 4 and 11): what a row
/// `=` and `<>` are not, which are bound to the `AND` and the `OR` of their pairs. Each
/// pair compares as its two elements would alone, by its own `By`.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum RowForm {
    /// `(l1, ...) op (r1, ...)`, `op` one of `<`, `<=`, `>` and `>=`: the first pair that
    /// is not equal decides, NULL if it holds a NULL; `by` for each pair.
    Compare {
        op: CompareOp,
        left: Vec<Bound>,
        right: Vec<Bound>,
        by: Vec<By>,
        span: Span,
    },
    /// `(x1, ...) [NOT] BETWEEN (l1, ...) AND (h1, ...)`: `x >= low AND x <= high`, each
    /// bound's element with how it compares with the operand's element of its position.
    /// The operand is held once and each of its elements evaluated at most once, when the
    /// first pair that needs it is reached, so that a row `BETWEEN` nested through its
    /// operand neither copies nor evaluates the level below twice.
    Between {
        operand: Vec<Bound>,
        low: Vec<(Bound, By)>,
        high: Vec<(Bound, By)>,
        negated: bool,
        span: Span,
    },
    /// `(x1, ...) [NOT] IN ((e11, ...), ...)`, each element with how it compares with the
    /// operand's element of its position.
    In {
        operand: Vec<Bound>,
        list: Vec<Vec<(Bound, By)>>,
        negated: bool,
        span: Span,
    },
    /// `(x1, ...) [NOT] IN (subquery)`, and `= ANY` and `<> ALL` (negated): each row of
    /// the subquery compared with the operand pair by pair, by `by`.
    InSubquery {
        operand: Vec<Bound>,
        subquery: Box<Subquery>,
        by: Vec<By>,
        negated: bool,
        span: Span,
    },
    /// `(x1, ...) op ANY (subquery)` or `ALL`, never `= ANY` or `<> ALL`: each row of the
    /// subquery compared with the operand as two rows are by `op`.
    Quantified {
        operand: Vec<Bound>,
        op: CompareOp,
        all: bool,
        subquery: Box<Subquery>,
        by: Vec<By>,
        span: Span,
    },
    /// This column of a row subquery's one row, NULL for no row: a subquery across a
    /// comparison from a row, or the value of an assignment to several columns. The
    /// elements of one row subquery hold one number, so that one run gives them all.
    Element(RowColumn),
}

/// A column of a row subquery (`docs/sql-row-values-plan.md`, section 11): the
/// subquery, one plan shared by its columns, so that a row subquery's plan is held once
/// however many of its columns are read and nested ones do not multiply; and the column.
/// Its `Debug` form shows the subquery at its first column and only its number at the
/// others; two are equal where they share the subquery or it is equal.
#[derive(Clone)]
pub(super) struct RowColumn {
    pub(super) subquery: Arc<Subquery>,
    pub(super) column: usize,
}

impl std::fmt::Debug for RowColumn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut s = f.debug_struct("RowColumn");
        if self.column == 0 {
            s.field("subquery", &*self.subquery);
        } else {
            s.field("subquery", &format_args!("#{}", self.subquery.id));
        }
        s.field("column", &self.column).finish()
    }
}

impl PartialEq for RowColumn {
    fn eq(&self, other: &Self) -> bool {
        self.column == other.column
            && (Arc::ptr_eq(&self.subquery, &other.subquery) || self.subquery == other.subquery)
    }
}

/// Whether two row forms are the same node, as [`Bound::same_node`] says of a `Bound`:
/// their operands pushed to `pairs`. One that holds a subquery (`InSubquery`,
/// `Quantified`, `Element`) is never the same as anything.
fn same_row<'a>(a: &'a RowForm, b: &'a RowForm, pairs: &mut Vec<(&'a Bound, &'a Bound)>) -> bool {
    // Two rows of elements, each with its `By`, of one length and the same `By`s.
    fn of_pairs<'a>(
        a: &'a [(Bound, By)],
        b: &'a [(Bound, By)],
        pairs: &mut Vec<(&'a Bound, &'a Bound)>,
    ) -> bool {
        if a.len() != b.len() || a.iter().zip(b).any(|(x, y)| x.1 != y.1) {
            return false;
        }
        pairs.extend(a.iter().zip(b).map(|(x, y)| (&x.0, &y.0)));
        true
    }
    fn of<'a>(a: &'a [Bound], b: &'a [Bound], pairs: &mut Vec<(&'a Bound, &'a Bound)>) -> bool {
        if a.len() != b.len() {
            return false;
        }
        pairs.extend(a.iter().zip(b));
        true
    }
    match (a, b) {
        (
            RowForm::Compare {
                op: oa,
                left: la,
                right: ra,
                by: ba,
                ..
            },
            RowForm::Compare {
                op: ob,
                left: lb,
                right: rb,
                by: bb,
                ..
            },
        ) => oa == ob && ba == bb && of(la, lb, pairs) && of(ra, rb, pairs),
        (
            RowForm::Between {
                operand: xa,
                low: la,
                high: ha,
                negated: na,
                ..
            },
            RowForm::Between {
                operand: xb,
                low: lb,
                high: hb,
                negated: nb,
                ..
            },
        ) => na == nb && of(xa, xb, pairs) && of_pairs(la, lb, pairs) && of_pairs(ha, hb, pairs),
        (
            RowForm::In {
                operand: xa,
                list: la,
                negated: na,
                ..
            },
            RowForm::In {
                operand: xb,
                list: lb,
                negated: nb,
                ..
            },
        ) => {
            na == nb
                && la.len() == lb.len()
                && of(xa, xb, pairs)
                && la.iter().zip(lb).all(|(a, b)| of_pairs(a, b, pairs))
        }
        _ => false,
    }
}

/// What [`Bound::alike`] has still to compare (`docs/sql-proofs-plan.md`, section 4): pairs
/// of expressions, and pairs of subqueries' blocks, which `block::alike_blocks` takes
/// apart into more pairs. A loop over the two lists: nothing recurses.
#[derive(Default)]
pub(in crate::sql) struct Alike<'a> {
    pub(in crate::sql) bounds: Vec<(&'a Bound, &'a Bound)>,
    pub(in crate::sql) blocks: Vec<(&'a Blocks, &'a Blocks)>,
}

impl<'a> Alike<'a> {
    /// Whether every pair is alike.
    pub(in crate::sql) fn run(mut self) -> bool {
        loop {
            if let Some((a, b)) = self.bounds.pop() {
                if !a.alike_node(b, &mut self) {
                    return false;
                }
            } else if let Some((a, b)) = self.blocks.pop() {
                if !crate::sql::plan::block::alike_blocks(a, b, &mut self) {
                    return false;
                }
            } else {
                return true;
            }
        }
    }
}

/// Whether `a` and `b`, the left operands of two comparisons, are of one form, and for a
/// column, a constant or a captured value equal: then the two comparisons' operands are
/// paired straight.
fn one_form(a: &Bound, b: &Bound) -> bool {
    match (a, b) {
        (Bound::Column(_) | Bound::Const(_) | Bound::Outer(_), _) => a == b,
        _ => std::mem::discriminant(a) == std::mem::discriminant(b),
    }
}

/// An answer of [`Bound::refuses`] for a node, for a row in which every column it names is
/// NULL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    /// NULL, or an error.
    Null,
    /// FALSE or NULL, or an error.
    NotTrue,
    /// Anything.
    Unknown,
}

impl Subquery {
    /// Whether it and `other` take the same captures and their blocks, still bound, are
    /// alike: the captures compared here, an alias's value and the blocks pushed to `work`.
    /// A subquery read already is alike nothing.
    fn alike_into<'a>(&'a self, other: &'a Subquery, work: &mut Alike<'a>) -> bool {
        let (Some(a), Some(b)) = (&self.bound, &other.bound) else {
            return false;
        };
        if self.captures.len() != other.captures.len() {
            return false;
        }
        for pair in self.captures.iter().zip(&other.captures) {
            match pair {
                (Capture::Column(p), Capture::Column(q)) if p == q => {}
                (Capture::Outer(j), Capture::Outer(k)) if j == k => {}
                (Capture::Alias(x), Capture::Alias(y)) => work.bounds.push((x, y)),
                _ => return false,
            }
        }
        work.blocks.push((a, b));
        true
    }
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
/// plan, and what it takes from the query around it. It is bound, its blocks held, until
/// the read half of the block around it chooses its reads
/// (`docs/sql-planner-form-plan.md`, section 6), and finished after: its plan in `node`.
/// Its `Debug` form shows its number, its plan, its captures and its span.
#[derive(Clone, PartialEq)]
pub(super) struct Subquery {
    /// Its number among the statement's subqueries: what a result kept is kept by.
    pub(super) id: usize,
    /// A `Node::Query`, a `Node::Join` or a `Node::Union`, its expressions reading the
    /// values captured as `Bound::Outer`: `Node::Nothing` until its reads are chosen.
    pub(super) node: crate::sql::plan::Node,
    /// Its blocks until then, `None` once `node` is its plan.
    pub(super) bound: Option<Blocks>,
    /// Where each captured value comes from, in the order first named: none for an
    /// uncorrelated subquery.
    pub(super) captures: Vec<Capture>,
    /// The form's span: a scalar's and an `EXISTS`'s, or the whole `IN`'s or quantified
    /// comparison's.
    pub(super) span: Span,
    /// An uncorrelated quantified comparison's edges, read from an index in place of its rows
    /// (`docs/sql-new-reads-plan.md`, section 9), set once its plan is finished: `None` for
    /// its rows run.
    pub(super) edges: Option<Box<crate::sql::plan::EdgesRead>>,
}

impl std::fmt::Debug for Subquery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut s = f.debug_struct("Subquery");
        s.field("id", &self.id)
            .field("node", &self.node)
            .field("captures", &self.captures)
            .field("span", &self.span);
        // Left out where there is none, so that a plan's form is as it was.
        if let Some(edges) = &self.edges {
            s.field("edges", edges);
        }
        s.finish()
    }
}

/// The subquery a form holds, as a walk of a bound expression reaches it: one of its own,
/// boxed, or a column of a row subquery, whose one `Arc` its columns share.
pub(super) enum Held<'a> {
    Subquery(&'a Subquery),
    Row(&'a RowColumn),
}

impl<'a> Held<'a> {
    /// Where the subquery's captured values come from.
    pub(super) fn captures(&self) -> &'a [Capture] {
        match self {
            Held::Subquery(subquery) => &subquery.captures,
            Held::Row(element) => &element.subquery.captures,
        }
    }
}

/// [`Held`], to be changed.
pub(super) enum HeldMut<'a> {
    Subquery(&'a mut Subquery),
    Row(&'a mut RowColumn),
}

/// A form's operands, the expressions of its own row it evaluates (not a subquery's own
/// expressions, nor its captures), pushed to `$stack`, and the subquery it holds: the one
/// list [`Bound::parts`] and [`Bound::parts_mut`] are made of, so that a new form is added
/// to the walks in one place. `$iter` is `iter` or `iter_mut`, and `$m` is `mut` for the
/// second.
macro_rules! parts {
    ($bound:expr, $stack:expr, $held:ident, $iter:ident $(, $m:tt)?) => {
        match $bound {
            Bound::Const(_) | Bound::Column(_) | Bound::Outer(_) => None,
            Bound::Scalar(subquery) | Bound::Exists(subquery) => Some($held::Subquery(subquery)),
            Bound::Not(operand)
            | Bound::Negate { operand, .. }
            | Bound::IsNull { operand, .. }
            | Bound::IsBoolean { operand, .. }
            | Bound::Cast { operand, .. } => {
                $stack.push(operand);
                None
            }
            Bound::InSubquery {
                operand, subquery, ..
            } => {
                $stack.push(operand);
                Some($held::Subquery(subquery))
            }
            Bound::Quantified { operand, rest } => {
                $stack.push(operand);
                Some($held::Subquery(& $($m)? rest.subquery))
            }
            Bound::Logical { operands, .. } => {
                $stack.extend(operands);
                None
            }
            Bound::Compare { left, right, .. } | Bound::Arithmetic { left, right, .. } => {
                $stack.push(left);
                $stack.push(right);
                None
            }
            Bound::Between {
                operand, low, high, ..
            } => {
                $stack.push(operand);
                $stack.push(low);
                $stack.push(high);
                None
            }
            Bound::In { operand, list, .. } => {
                $stack.push(operand);
                $stack.extend(list.$iter().map(|(e, _)| e));
                None
            }
            Bound::Call { args, .. } => {
                $stack.extend(args);
                None
            }
            Bound::Row(form) => match & $($m)? **form {
                RowForm::Compare { left, right, .. } => {
                    $stack.extend(left);
                    $stack.extend(right);
                    None
                }
                RowForm::Between {
                    operand, low, high, ..
                } => {
                    $stack.extend(operand);
                    $stack.extend(low.$iter().chain(high).map(|(e, _)| e));
                    None
                }
                RowForm::In { operand, list, .. } => {
                    $stack.extend(operand);
                    $stack.extend(list.$iter().flatten().map(|(e, _)| e));
                    None
                }
                RowForm::InSubquery {
                    operand, subquery, ..
                }
                | RowForm::Quantified {
                    operand, subquery, ..
                } => {
                    $stack.extend(operand);
                    Some($held::Subquery(subquery))
                }
                RowForm::Element(element) => Some($held::Row(element)),
            },
            Bound::Like { value, pattern, .. } => {
                $stack.push(value);
                if let Pattern::Operands { pattern, escape } = & $($m)? **pattern {
                    $stack.push(pattern);
                    if let Some(escape) = escape {
                        $stack.push(escape);
                    }
                }
                None
            }
        }
    };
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

/// `capture`, a column of the row around a subquery or a value captured further out,
/// moved as [`Bound::moved`] moves the expression that holds the subquery: a column's
/// position put through `column`, and, where `outer` is given, a captured value made what
/// `outer`'s expression of its number is (a column, a value captured further out, or any
/// other, an alias's value).
fn moved_capture(capture: &mut Capture, column: &dyn Fn(usize) -> usize, outer: Option<&[Bound]>) {
    match capture {
        Capture::Column(p) => *p = column(*p),
        Capture::Outer(k) => {
            if let Some(outer) = outer {
                *capture = match &outer[*k] {
                    Bound::Column(p) => Capture::Column(*p),
                    Bound::Outer(j) => Capture::Outer(*j),
                    other => Capture::Alias(other.clone()),
                };
            }
        }
        Capture::Alias(_) => unreachable!("an alias's value is walked"),
    }
}

/// What a column becomes where [`Bound::placed`] puts it in place: another position, or a
/// value cloned there (`docs/sql-from-merge-plan.md`, section 4).
#[derive(Debug, Clone, Copy)]
pub(super) enum Placed<'a> {
    Column(usize),
    Value(&'a Bound),
}

/// `capture`, a column of the row around a subquery or a value captured further out, put
/// in place as [`Bound::placed`] puts the expression that holds the subquery: a column's
/// position put through `column`, a column given a value captured as an alias's value,
/// unless the value is a bare column. A value captured further out is left: a merge puts
/// in place no captured value.
fn placed_capture<'v>(capture: &mut Capture, column: &dyn Fn(usize) -> Placed<'v>) {
    match capture {
        Capture::Column(p) => {
            *capture = match column(*p) {
                Placed::Column(q) => Capture::Column(q),
                Placed::Value(Bound::Column(q)) => Capture::Column(*q),
                Placed::Value(value) => Capture::Alias(value.clone()),
            };
        }
        Capture::Outer(_) => {}
        Capture::Alias(_) => unreachable!("an alias's value is walked"),
    }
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

impl CompareOp {
    /// The comparison with its operands swapped: `a < b` is `b > a`.
    pub(super) fn mirrored(self) -> CompareOp {
        match self {
            CompareOp::Eq => CompareOp::Eq,
            CompareOp::NotEq => CompareOp::NotEq,
            CompareOp::Lt => CompareOp::Gt,
            CompareOp::LtEq => CompareOp::GtEq,
            CompareOp::Gt => CompareOp::Lt,
            CompareOp::GtEq => CompareOp::LtEq,
        }
    }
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
            let Some(held) = bound.parts(&mut stack) else {
                continue;
            };
            for capture in held.captures() {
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
            let Some(held) = bound.parts(&mut stack) else {
                continue;
            };
            for capture in held.captures() {
                match capture {
                    Capture::Column(_) => {}
                    Capture::Outer(_) => return true,
                    Capture::Alias(value) => stack.push(value),
                }
            }
        }
        false
    }

    /// Every position it reads put through `column`, and, where `outer` is given, every
    /// captured value of its own replaced by `outer`'s expression of that number
    /// (`docs/sql-planner-form-plan.md`, section 9): what joining two blocks does to an
    /// expression of one of them, its row made wider and a captured value put back where it
    /// came from. It reaches what [`Self::columns`] reaches: a `Column` among its operands,
    /// an `Outer` among them, and a subquery's captures, which are part of the expression
    /// that holds the subquery (a column moved as a column is, an alias's value walked, and
    /// with `outer` given a captured value of its own made what `outer` says: a column, a
    /// value captured further out, or an alias's value). A subquery's own expressions are
    /// not touched: their positions are its own block's, and their `Outer`s number its own
    /// captures. A loop over a list of its own; it recurses only into the captures of a row
    /// subquery, whose columns share one `Arc` and are moved once, and still share one
    /// within this call (columns of one row subquery under two expressions moved apart each
    /// get a plan of their own, which the read half shares again by its number); one that
    /// captures nothing, with nothing to move, is left as it is.
    /// It is for a bound expression: a finished plan holds positions it does not reach (a
    /// made read's templates, a lookup's values, a step's `start`). The proofs' `merged` and
    /// `drop_source` call it (`docs/sql-proofs-plan.md`, sections 6 and 12).
    pub(super) fn moved(&mut self, column: &dyn Fn(usize) -> usize, outer: Option<&[Bound]>) {
        // A row subquery's plans by the address of the one its columns shared, once moved.
        let mut rows: Vec<(*const Subquery, Arc<Subquery>)> = Vec::new();
        let mut stack = vec![self];
        while let Some(bound) = stack.pop() {
            match bound {
                Bound::Column(p) => {
                    *p = column(*p);
                    continue;
                }
                Bound::Outer(k) => {
                    let k = *k;
                    if let Some(outer) = outer {
                        *bound = outer[k].clone();
                    }
                    continue;
                }
                _ => {}
            }
            match bound.parts_mut(&mut stack) {
                None => {}
                Some(HeldMut::Subquery(subquery)) => {
                    for capture in &mut subquery.captures {
                        if let Capture::Alias(value) = capture {
                            stack.push(value);
                        } else {
                            moved_capture(capture, column, outer);
                        }
                    }
                }
                Some(HeldMut::Row(element)) => {
                    if element.subquery.captures.is_empty() {
                        continue;
                    }
                    let shared = Arc::as_ptr(&element.subquery);
                    if let Some((_, done)) = rows.iter().find(|(p, _)| *p == shared) {
                        element.subquery = done.clone();
                        continue;
                    }
                    let mut subquery = (*element.subquery).clone();
                    for capture in &mut subquery.captures {
                        match capture {
                            Capture::Alias(value) => value.moved(column, outer),
                            other => moved_capture(other, column, outer),
                        }
                    }
                    let done = Arc::new(subquery);
                    rows.push((shared, done.clone()));
                    element.subquery = done;
                }
            }
        }
    }

    /// Every column it names put in place by `column` (`docs/sql-from-merge-plan.md`,
    /// section 4): a position to another position, or to a value, which is cloned in its
    /// place, as a merge puts a subquery's item where the block around names its column. It
    /// reaches what [`Self::moved`] reaches: a `Column` among its operands, and a
    /// subquery's captures, a column captured made the column given or, for a value that is
    /// no bare column, the value as an alias's (`Capture::Alias`), an alias's value walked;
    /// a row subquery's captures as `moved` does them, its columns sharing one `Arc` after.
    /// A subquery's own expressions are not touched, and neither is a value it has put in:
    /// the values given are over the row already. A loop over a list of its own, which
    /// recurses only into the captures of a row subquery, as `moved` does. Whether it put
    /// a constant in: then a form may be left with constants alone, which
    /// [`Self::folded`] folds.
    pub(super) fn placed<'v>(&mut self, column: &dyn Fn(usize) -> Placed<'v>) -> bool {
        let mut constant = false;
        let mut rows: Vec<(*const Subquery, Arc<Subquery>)> = Vec::new();
        let mut stack = vec![self];
        while let Some(bound) = stack.pop() {
            if let Bound::Column(p) = bound {
                match column(*p) {
                    Placed::Column(q) => *p = q,
                    Placed::Value(value) => {
                        constant |= value.is_const();
                        *bound = value.clone();
                    }
                }
                continue;
            }
            match bound.parts_mut(&mut stack) {
                None => {}
                Some(HeldMut::Subquery(subquery)) => {
                    for capture in &mut subquery.captures {
                        match capture {
                            Capture::Alias(value) => stack.push(value),
                            other => placed_capture(other, column),
                        }
                    }
                }
                Some(HeldMut::Row(element)) => {
                    if element.subquery.captures.is_empty() {
                        continue;
                    }
                    let shared = Arc::as_ptr(&element.subquery);
                    if let Some((_, done)) = rows.iter().find(|(p, _)| *p == shared) {
                        element.subquery = done.clone();
                        continue;
                    }
                    let mut subquery = (*element.subquery).clone();
                    for capture in &mut subquery.captures {
                        match capture {
                            Capture::Alias(value) => constant |= value.placed(column),
                            other => placed_capture(other, column),
                        }
                    }
                    let done = Arc::new(subquery);
                    rows.push((shared, done.clone()));
                    element.subquery = done;
                }
            }
        }
        constant
    }

    /// Each form whose operands are all constants folded to its value, from the
    /// constants up, as the binder folds when it binds (`fold`): one that fails is left
    /// as it is, to fail at a row where it fails (`docs/sql-from-merge-plan.md`, section
    /// 4). For a tree a merge put constants in: the binder left no other such form. Rounds
    /// of a loop over a list of its own, each folding one level more, until one folds
    /// nothing: it does not recurse.
    pub(super) fn folded(&mut self, collations: &crate::model::tables::Collations) {
        let env = eval::Env::plain(collations);
        loop {
            let mut changed = false;
            let mut stack = vec![&mut *self];
            while let Some(bound) = stack.pop() {
                if bind::foldable(bound) {
                    let value = match eval::eval(bound, &[], &env) {
                        Ok(value) => Some(value.into_owned()),
                        Err(_) => None,
                    };
                    if let Some(value) = value {
                        *bound = Bound::Const(value);
                        changed = true;
                    }
                    continue;
                }
                let _ = bound.parts_mut(&mut stack);
            }
            if !changed {
                return;
            }
        }
    }

    /// How many nodes it has (`docs/sql-from-merge-plan.md`, section 4), a subquery
    /// counted as one with its operands: what a copy of it costs. A loop.
    pub(super) fn nodes(&self) -> usize {
        let mut count = 0;
        let mut stack = vec![self];
        while let Some(bound) = stack.pop() {
            count += 1;
            let _ = bound.parts(&mut stack);
        }
        count
    }

    /// The levels of its tallest path (section 4): 1 for a constant or a column. A
    /// loop, a subquery's captures not among them.
    pub(super) fn height(&self) -> usize {
        let mut tallest = 0;
        let mut stack = vec![(self, 1)];
        let mut operands = Vec::new();
        while let Some((bound, level)) = stack.pop() {
            tallest = tallest.max(level);
            let _ = bound.parts(&mut operands);
            stack.extend(operands.drain(..).map(|b| (b, level + 1)));
        }
        tallest
    }

    /// Each column it names pushed to `out` with the depth it stands at, the root at 0
    /// (section 4): a `Column` among its operands, and a column a subquery captures, at 0,
    /// or one an alias's value in a capture names, at its depth in that value, which is
    /// evaluated as a tree of its own. A loop.
    pub(super) fn named(&self, out: &mut Vec<(usize, usize)>) {
        let mut stack = vec![(self, 0)];
        let mut operands = Vec::new();
        while let Some((bound, depth)) = stack.pop() {
            if let Bound::Column(p) = bound {
                out.push((*p, depth));
                continue;
            }
            let held = bound.parts(&mut operands);
            stack.extend(operands.drain(..).map(|b| (b, depth + 1)));
            for capture in held.iter().flat_map(|h| h.captures()) {
                match capture {
                    Capture::Column(p) => out.push((*p, 0)),
                    Capture::Outer(_) => {}
                    Capture::Alias(value) => stack.push((value, 0)),
                }
            }
        }
    }

    /// Whether it holds a subquery anywhere among its operands, or in an alias's value
    /// a subquery of it captures. A loop.
    pub(super) fn holds_subquery(&self) -> bool {
        let mut stack = vec![self];
        while let Some(bound) = stack.pop() {
            if bound.parts(&mut stack).is_some() {
                return true;
            }
        }
        false
    }

    /// Whether evaluating it can raise an error (`docs/sql-conditions-plan.md`, section
    /// 5): no for a constant, a column, a captured value, `NOT`, `AND` and `OR`, a
    /// comparison, `BETWEEN`, `IN` of a list, `IS [NOT] NULL` and `IS [NOT] TRUE` or
    /// `FALSE`, each over operands that cannot fail; yes for every other form. Read from
    /// `eval.rs`: `eval` borrows a constant, a column and a captured value; `not`,
    /// `logical`, `is_null` and `is_boolean` raise nothing of their own; `compare`,
    /// `between` and `in_list` raise only what `order` does, "values that do not
    /// compare", which needs a pair the binder's `by` never lets through (two values of
    /// one type, TEXT by a collation the handle has, or an INTEGER and a REAL). A loop
    /// over a list of its own: it does not recurse. Its answer decides a conjunct's place
    /// in a filter (`docs/sql-filter-order-plan.md`): one that cannot fail is evaluated
    /// ahead of those that can, so a form wrongly called safe there would add an error
    /// (`filter_order::what_cannot_fail_raises_nothing` holds it against the evaluator).
    pub(super) fn fails(&self) -> bool {
        let mut stack = vec![self];
        while let Some(bound) = stack.pop() {
            match bound {
                Bound::Const(_) | Bound::Column(_) | Bound::Outer(_) => {}
                Bound::Not(operand)
                | Bound::IsNull { operand, .. }
                | Bound::IsBoolean { operand, .. } => stack.push(operand),
                Bound::Logical { operands, .. } => stack.extend(operands),
                Bound::Compare { left, right, .. } => stack.extend([&**left, &**right]),
                Bound::Between {
                    operand, low, high, ..
                } => stack.extend([&**operand, &**low, &**high]),
                Bound::In { operand, list, .. } => {
                    stack.push(operand);
                    stack.extend(list.iter().map(|(e, _)| e));
                }
                _ => return true,
            }
        }
        false
    }

    /// Whether it is the same expression as `other`, spans aside
    /// (`docs/sql-conditions-plan.md`, section 4): the same form, operator, `By`s,
    /// collation, `negated`, function and type, constants equal by `Value`'s `==` (a
    /// REAL's bits), and the operands the same in the order written, so that `a = b` is
    /// not `b = a`. Anything that holds a subquery, and a `LIKE` whose pattern was not read
    /// when the plan was made, is never the same as anything. It may say two expressions
    /// that are the same are not; it never says two that are not are. A loop over a list
    /// of pairs of its own: it does not recurse.
    pub(super) fn same(&self, other: &Bound) -> bool {
        let mut pairs = vec![(self, other)];
        while let Some((a, b)) = pairs.pop() {
            if !a.same_node(b, &mut pairs) {
                return false;
            }
        }
        true
    }

    /// Whether `self` and `other` are the same node, their operands aside, which it pushes
    /// to `pairs`, each with the other's of its place, once it has found the counts equal.
    fn same_node<'a>(&'a self, other: &'a Bound, pairs: &mut Vec<(&'a Bound, &'a Bound)>) -> bool {
        use Bound as B;
        match (self, other) {
            (B::Const(a), B::Const(b)) => a == b,
            (B::Column(a), B::Column(b)) | (B::Outer(a), B::Outer(b)) => a == b,
            (B::Not(a), B::Not(b))
            | (B::Negate { operand: a, .. }, B::Negate { operand: b, .. }) => {
                pairs.push((a, b));
                true
            }
            (
                B::Logical {
                    op: oa,
                    operands: a,
                },
                B::Logical {
                    op: ob,
                    operands: b,
                },
            ) => {
                if oa != ob || a.len() != b.len() {
                    return false;
                }
                pairs.extend(a.iter().zip(b));
                true
            }
            (
                B::Compare {
                    op: oa,
                    left: la,
                    right: ra,
                    by: ba,
                    ..
                },
                B::Compare {
                    op: ob,
                    left: lb,
                    right: rb,
                    by: bb,
                    ..
                },
            ) => {
                if oa != ob || ba != bb {
                    return false;
                }
                pairs.extend([(&**la, &**lb), (&**ra, &**rb)]);
                true
            }
            (
                B::Between {
                    operand: xa,
                    low: la,
                    high: ha,
                    negated: na,
                    by: ba,
                    ..
                },
                B::Between {
                    operand: xb,
                    low: lb,
                    high: hb,
                    negated: nb,
                    by: bb,
                    ..
                },
            ) => {
                if na != nb || ba != bb {
                    return false;
                }
                pairs.extend([(&**xa, &**xb), (&**la, &**lb), (&**ha, &**hb)]);
                true
            }
            (
                B::In {
                    operand: xa,
                    list: la,
                    negated: na,
                    ..
                },
                B::In {
                    operand: xb,
                    list: lb,
                    negated: nb,
                    ..
                },
            ) => {
                if na != nb
                    || la.len() != lb.len()
                    || la.iter().zip(lb.iter()).any(|(a, b)| a.1 != b.1)
                {
                    return false;
                }
                pairs.push((xa, xb));
                pairs.extend(la.iter().zip(lb.iter()).map(|(a, b)| (&a.0, &b.0)));
                true
            }
            (
                B::IsNull {
                    operand: a,
                    negated: na,
                },
                B::IsNull {
                    operand: b,
                    negated: nb,
                },
            ) => {
                pairs.push((a, b));
                na == nb
            }
            (
                B::IsBoolean {
                    operand: a,
                    value: va,
                    negated: na,
                },
                B::IsBoolean {
                    operand: b,
                    value: vb,
                    negated: nb,
                },
            ) => {
                pairs.push((a, b));
                va == vb && na == nb
            }
            (
                B::Arithmetic {
                    op: oa,
                    left: la,
                    right: ra,
                    ..
                },
                B::Arithmetic {
                    op: ob,
                    left: lb,
                    right: rb,
                    ..
                },
            ) => {
                pairs.extend([(&**la, &**lb), (&**ra, &**rb)]);
                oa == ob
            }
            (
                B::Cast {
                    operand: a, to: ta, ..
                },
                B::Cast {
                    operand: b, to: tb, ..
                },
            ) => {
                pairs.push((a, b));
                ta == tb
            }
            (
                B::Call {
                    function: fa,
                    args: aa,
                    by: ba,
                    ..
                },
                B::Call {
                    function: fb,
                    args: ab,
                    by: bb,
                    ..
                },
            ) => {
                if fa != fb || ba != bb || aa.len() != ab.len() {
                    return false;
                }
                pairs.extend(aa.iter().zip(ab));
                true
            }
            (
                B::Like {
                    value: va,
                    pattern: pa,
                    negated: na,
                    collation: ca,
                    ..
                },
                B::Like {
                    value: vb,
                    pattern: pb,
                    negated: nb,
                    collation: cb,
                    ..
                },
            ) => {
                // A pattern read for each row is an operand, which may fail: never the same.
                let (Pattern::Read(a), Pattern::Read(b)) = (&**pa, &**pb) else {
                    return false;
                };
                pairs.push((va, vb));
                a == b && na == nb && ca == cb
            }
            (B::Row(a), B::Row(b)) => same_row(a, b, pairs),
            // A subquery (`Scalar`, `Exists`, `InSubquery`, `Quantified`), and two forms that
            // differ.
            _ => false,
        }
    }

    /// Whether it is the same expression as `other` by a wider test than [`Self::same`]
    /// (`docs/sql-proofs-plan.md`, section 4): `same`'s, and besides a comparison alike its
    /// mirror (`a = b` and `b = a`, `a < b` and `b > a`, by the same `By`), and two
    /// subqueries in the same form, with the same `By`, operator and quantifier, the same
    /// captures and blocks that are alike ([`Blocks::alike`]). For `=` and `<>` the
    /// operands are paired straight where the two left operands are of one form (and, for a
    /// column, a constant or a captured value, equal), crossed otherwise: one pairing is
    /// tried, never both. It may say two expressions that are the same are not; it never
    /// says two that are not are. A loop over lists of pairs of its own, of expressions
    /// and of blocks: it does not recurse.
    pub(super) fn alike(&self, other: &Bound) -> bool {
        let mut work = Alike::default();
        work.bounds.push((self, other));
        work.run()
    }

    /// Whether `self` and `other` are alike as nodes, their operands and their subqueries'
    /// blocks aside, which it pushes to `work`.
    fn alike_node<'a>(&'a self, other: &'a Bound, work: &mut Alike<'a>) -> bool {
        use Bound as B;
        match (self, other) {
            (
                B::Compare {
                    op: oa,
                    left: la,
                    right: ra,
                    by: ba,
                    ..
                },
                B::Compare {
                    op: ob,
                    left: lb,
                    right: rb,
                    by: bb,
                    ..
                },
            ) => {
                if ba != bb {
                    return false;
                }
                let straight = if oa == ob {
                    !matches!(oa, CompareOp::Eq | CompareOp::NotEq) || one_form(la, lb)
                } else if oa.mirrored() == *ob {
                    false
                } else {
                    return false;
                };
                if straight {
                    work.bounds.extend([(&**la, &**lb), (&**ra, &**rb)]);
                } else {
                    work.bounds.extend([(&**la, &**rb), (&**ra, &**lb)]);
                }
                true
            }
            (B::Scalar(a), B::Scalar(b)) | (B::Exists(a), B::Exists(b)) => a.alike_into(b, work),
            (
                B::InSubquery {
                    operand: xa,
                    subquery: sa,
                    by: ba,
                    negated: na,
                    ..
                },
                B::InSubquery {
                    operand: xb,
                    subquery: sb,
                    by: bb,
                    negated: nb,
                    ..
                },
            ) => {
                if ba != bb || na != nb {
                    return false;
                }
                work.bounds.push((xa, xb));
                sa.alike_into(sb, work)
            }
            (
                B::Quantified {
                    operand: xa,
                    rest: qa,
                },
                B::Quantified {
                    operand: xb,
                    rest: qb,
                },
            ) => {
                if qa.op != qb.op || qa.all != qb.all || qa.by != qb.by {
                    return false;
                }
                work.bounds.push((xa, xb));
                qa.subquery.alike_into(&qb.subquery, work)
            }
            (B::Row(a), B::Row(b)) => match (&**a, &**b) {
                (
                    RowForm::InSubquery {
                        operand: xa,
                        subquery: sa,
                        by: ba,
                        negated: na,
                        ..
                    },
                    RowForm::InSubquery {
                        operand: xb,
                        subquery: sb,
                        by: bb,
                        negated: nb,
                        ..
                    },
                ) => {
                    if ba != bb || na != nb || xa.len() != xb.len() {
                        return false;
                    }
                    work.bounds.extend(xa.iter().zip(xb));
                    sa.alike_into(sb, work)
                }
                (
                    RowForm::Quantified {
                        operand: xa,
                        op: oa,
                        all: aa,
                        subquery: sa,
                        by: ba,
                        ..
                    },
                    RowForm::Quantified {
                        operand: xb,
                        op: ob,
                        all: ab,
                        subquery: sb,
                        by: bb,
                        ..
                    },
                ) => {
                    if oa != ob || aa != ab || ba != bb || xa.len() != xb.len() {
                        return false;
                    }
                    work.bounds.extend(xa.iter().zip(xb));
                    sa.alike_into(sb, work)
                }
                _ => same_row(a, b, &mut work.bounds),
            },
            _ => self.same_node(other, &mut work.bounds),
        }
    }

    /// Whether it is never TRUE for a row in which every column `null` names is NULL
    /// (`docs/sql-proofs-plan.md`, section 4), raising an error counted as not TRUE: a loop
    /// of its own, which gives each node of the expression one of three answers, its
    /// operands' first, and does not recurse. Read from `eval.rs`, form by form:
    ///
    /// | Form | Answer |
    /// | --- | --- |
    /// | A column `null` names | NULL |
    /// | Unary `-`, arithmetic, `CAST`, a call but `coalesce` and `nullif`: an operand NULL | NULL |
    /// | A comparison, either operand NULL | NULL |
    /// | `x [NOT] BETWEEN l AND h`, `x` NULL; not negated, `l` or `h` NULL | NULL; not TRUE |
    /// | `x [NOT] IN (list)`, `x` NULL: the list not empty; empty and not negated | NULL; not TRUE |
    /// | `x [NOT] LIKE p [ESCAPE e]`, `x`, or a pattern or an escape read for each row, NULL | NULL |
    /// | `x IS NOT NULL`, `x` NULL; `x IS TRUE`, `x` not TRUE; `x IS FALSE`, `x` NULL | not TRUE |
    /// | `NOT x`, `x` NULL | NULL |
    /// | `AND`, an operand NULL or not TRUE | not TRUE |
    /// | `OR`, every operand NULL or not TRUE | not TRUE |
    /// | `x IN (subquery)` not negated, `x op ANY (subquery)`: `x` NULL | not TRUE |
    /// | Anything else | unknown |
    ///
    /// NULL is NULL or an error: `eval`'s functions give NULL for a NULL operand before
    /// they read the others' values, but evaluate every operand first, which may fail. It
    /// refuses where the answer is NULL or not TRUE.
    pub(super) fn refuses(&self, null: &dyn Fn(usize) -> bool) -> bool {
        // Each node's operands that its answer reads, after it: a node's are at
        // `first[i]..first[i + 1]`, and every one is later in the list than the node.
        let mut nodes: Vec<&Bound> = vec![self];
        let mut first: Vec<usize> = Vec::new();
        let mut i = 0;
        while i < nodes.len() {
            first.push(nodes.len());
            nodes[i].refusal_operands(&mut nodes);
            i += 1;
        }
        let mut answers = vec![Refusal::Unknown; nodes.len()];
        for i in (0..nodes.len()).rev() {
            let end = first.get(i + 1).copied().unwrap_or(nodes.len());
            answers[i] = nodes[i].refusal(&answers[first[i]..end], null);
        }
        answers[0] != Refusal::Unknown
    }

    /// Pushes the operands whose answers [`Self::refusal`] reads, in the order it reads
    /// them.
    fn refusal_operands<'a>(&'a self, nodes: &mut Vec<&'a Bound>) {
        match self {
            Bound::Not(x)
            | Bound::Negate { operand: x, .. }
            | Bound::Cast { operand: x, .. }
            | Bound::IsBoolean { operand: x, .. }
            | Bound::IsNull {
                operand: x,
                negated: true,
            }
            | Bound::In { operand: x, .. }
            | Bound::InSubquery {
                operand: x,
                negated: false,
                ..
            } => nodes.push(x),
            Bound::Quantified { operand, rest } if !rest.all => nodes.push(operand),
            Bound::Compare { left, right, .. } | Bound::Arithmetic { left, right, .. } => {
                nodes.extend([&**left, &**right]);
            }
            Bound::Between {
                operand, low, high, ..
            } => nodes.extend([&**operand, &**low, &**high]),
            Bound::Call { function, args, .. }
                if !matches!(function, Function::Coalesce | Function::Nullif) =>
            {
                nodes.extend(args);
            }
            Bound::Logical { operands, .. } => nodes.extend(operands),
            Bound::Like { value, pattern, .. } => {
                nodes.push(value);
                if let Pattern::Operands { pattern, escape } = &**pattern {
                    nodes.push(pattern);
                    nodes.extend(escape.as_deref());
                }
            }
            _ => {}
        }
    }

    /// Its answer for a row in which every column `null` names is NULL, given its
    /// operands' answers in the order [`Self::refusal_operands`] pushed them.
    fn refusal(&self, operands: &[Refusal], null: &dyn Fn(usize) -> bool) -> Refusal {
        use Refusal::{NotTrue, Null, Unknown};
        let any_null = operands.contains(&Null);
        let not_true = |r: &Refusal| matches!(r, Null | NotTrue);
        match self {
            Bound::Column(p) if null(*p) => Null,
            Bound::Negate { .. }
            | Bound::Arithmetic { .. }
            | Bound::Cast { .. }
            | Bound::Call { .. }
            | Bound::Compare { .. }
            | Bound::Like { .. }
            | Bound::Not(_)
                if any_null =>
            {
                Null
            }
            Bound::Between { negated, .. } => match (operands[0], negated) {
                (Null, _) => Null,
                (_, false) if operands[1] == Null || operands[2] == Null => NotTrue,
                _ => Unknown,
            },
            Bound::In { list, negated, .. } if operands[0] == Null => {
                if !list.is_empty() {
                    Null
                } else if !negated {
                    NotTrue
                } else {
                    Unknown
                }
            }
            Bound::IsNull { negated: true, .. } if operands[0] == Null => NotTrue,
            Bound::IsBoolean {
                value: true,
                negated: false,
                ..
            } if not_true(&operands[0]) => NotTrue,
            Bound::IsBoolean {
                value: false,
                negated: false,
                ..
            } if operands[0] == Null => NotTrue,
            Bound::Logical {
                op: LogicalOp::And, ..
            } if operands.iter().any(not_true) => NotTrue,
            Bound::Logical {
                op: LogicalOp::Or, ..
            } if operands.iter().all(not_true) => NotTrue,
            Bound::InSubquery { .. } | Bound::Quantified { .. } if any_null => NotTrue,
            _ => Unknown,
        }
    }

    /// Pushes its operands to `stack`, the expressions of its own row it evaluates (not a
    /// subquery's own expressions, nor its captures), and gives the subquery it holds, if
    /// it holds one.
    pub(super) fn parts<'a>(&'a self, stack: &mut Vec<&'a Bound>) -> Option<Held<'a>> {
        parts!(self, stack, Held, iter)
    }

    /// [`Self::parts`], to be changed.
    pub(super) fn parts_mut<'a>(
        &'a mut self,
        stack: &mut Vec<&'a mut Bound>,
    ) -> Option<HeldMut<'a>> {
        parts!(self, stack, HeldMut, iter_mut, mut)
    }
}
