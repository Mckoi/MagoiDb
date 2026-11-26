//! Binding (`docs/sql-expressions-plan.md`, sections 3, 4, 6 and 9): the walk that
//! refuses the forms the layer does not run, and the binder, which resolves names and
//! parameters, gives each expression its type and checks it, settles how each
//! comparison compares, and folds constants.
//!
//! **The order of refusals.** The walk for unsupported forms reads nothing and runs
//! first, over every expression of the query, each in its [`Place`]: an aggregate
//! where none may stand is refused there (`docs/sql-aggregates-plan.md`, section 5).
//! The binder then binds the operands of each form from left to right and checks each
//! type as soon as it is known: an operand that is wrong alone is refused before the
//! next is bound, and two that disagree once both are. So the first problem in the
//! order written is the one refused.
//!
//! **An aggregate query** (`docs/sql-aggregates-plan.md`, sections 8 to 10). Its
//! aggregates are bound, where the binder is told one may stand ([`Part`]), each to a
//! position after the source's columns, in the order written, so that an expression
//! over them reads a group row and a column keeps its position. And where it is told
//! to, a bare name that is no column finds a select item's alias ([`Alias`]), whose
//! bound value is copied in, not bound again.
//!
//! **The stack.** The binder recurses once for each level of the expression, so its
//! frames are kept small (the plan's section 12, measured in its step 7): [`Binder::bind`]
//! picks the function of a form and makes one call, so that its frame holds one
//! result and not one for each form; the walk returns its error boxed ([`Fails`]),
//! since `Error` is 112 bytes; and [`Typed`] is three words, its collation boxed.

use sqlparse::Span;
use sqlparse::ast::{
    BinaryOp, DataType, Expr, ExprKind, FunctionArgs, Ident, Quantifier, Query, UnaryOp,
};

use super::aggregate::Aggregate;
use super::eval::{Env, eval};
use super::func::{AggregateFn, FUNCTIONS, Named, Takes};
use super::like::Pattern;
use super::{ArithmeticOp, Bound, By, Capture, CompareOp, Fails, Subquery, cast};
use crate::model::tables::{Collations, Column, DEFAULT_COLLATION, Type, Value};
use crate::sql::names;
use crate::sql::params::Uses;
use crate::sql::plan::{Node, Planned};
use crate::sql::{Error, NameError, Params};

/// An aggregate inside another's argument, [`Error::Invalid`] at the inner call.
pub(in crate::sql) const INSIDE: &str = "an aggregate function inside an aggregate function";

/// An aggregate in a place that takes none and is not a query's `WHERE` or a plain
/// query's `ORDER BY`: a `GROUP BY`, a `LIMIT`, every expression of a write.
pub(in crate::sql) const OUTSIDE: &str =
    "an aggregate function outside a select item, `HAVING` and `ORDER BY`";

/// An aggregate in a query's `WHERE`, written there or through an alias.
const IN_WHERE: &str = "an aggregate function in `WHERE`";

/// An aggregate in a subquery whose argument reads the query around it alone
/// (`docs/sql-subqueries-plan.md`, section 11).
pub(in crate::sql) const ONLY_AROUND: &str =
    "an aggregate in a subquery that reads only the query around it";

/// Where an expression the walk is given stands, which says whether an aggregate may
/// stand in it (`docs/sql-aggregates-plan.md`, section 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::sql) enum Place {
    /// A select item of a query, and the `HAVING` and the `ORDER BY` of an aggregate
    /// query: an aggregate runs there, but not inside another.
    Aggregates,
    /// A query's `WHERE`.
    Where,
    /// The `ORDER BY` of a query that groups nothing.
    PlainOrder,
    /// Anywhere else but a window: a `GROUP BY`, an `ON`, every expression of an
    /// `UPDATE` or a `DELETE`, a value of `VALUES`.
    Elsewhere,
    /// A `LIMIT` or an `OFFSET`, settled when the plan is made: no aggregate and no
    /// subquery (`docs/sql-subqueries-plan.md`, assumption 10).
    Window,
}

impl Place {
    /// The refusal of an aggregate here, outside another aggregate.
    fn refusal(self) -> Option<&'static str> {
        match self {
            Place::Aggregates => None,
            Place::Where => Some(IN_WHERE),
            Place::PlainOrder => {
                Some("an aggregate function in the `ORDER BY` of a query that groups nothing")
            }
            Place::Elsewhere | Place::Window => Some(OUTSIDE),
        }
    }
}

/// What the walk for unsupported forms meets: an expression, or a subquery, which is
/// checked whole as a query is, where the walk meets it.
enum Walked<'e> {
    Expr(&'e Expr),
    Query(&'e Query),
}

/// Refuses the first form of expression in `expr` the layer does not run, in the
/// order written: `REGEXP`, a subquery in a `LIMIT` or an `OFFSET`, and an aggregate
/// where `place` takes none, or inside another ([`Error::Invalid`], at the call). It
/// goes into a call's arguments, an aggregate's included, and a `LIKE`'s operands, so
/// that a form inside one is refused first, as inside any other form; and into a
/// subquery, which it checks whole as a query where it meets it
/// (`docs/sql-subqueries-plan.md`, section 3), its aggregates the subquery's own. It
/// reads nothing, and walks with a list of its own, not by recursion but for the
/// check of a subquery. It gives whether it met an aggregate, which in a select item
/// makes the query an aggregate query.
pub(in crate::sql) fn check_supported<'e>(expr: &'e Expr, place: Place) -> Result<bool, Error> {
    let mut met = false;
    // Each expression or subquery, and whether it is inside an aggregate's argument.
    let mut stack = vec![(Walked::Expr(expr), false)];
    while let Some((walked, mut inside)) = stack.pop() {
        let expr = match walked {
            Walked::Expr(expr) => expr,
            Walked::Query(query) => {
                crate::sql::plan::query::check(query)?;
                continue;
            }
        };
        let subquery = matches!(
            expr.kind,
            ExprKind::Subquery(_)
                | ExprKind::Exists(_)
                | ExprKind::InSubquery { .. }
                | ExprKind::Quantified { .. }
        );
        if subquery && place == Place::Window {
            return Err(Error::Unsupported {
                what: "a subquery in LIMIT or OFFSET",
                span: Some(expr.span),
            });
        }
        if let ExprKind::Function { name, .. } = &expr.kind
            && is_aggregate(name)
        {
            let refusal = if inside {
                Some(INSIDE)
            } else {
                place.refusal()
            };
            if let Some(what) = refusal {
                return Err(Error::Invalid {
                    what,
                    span: expr.span,
                });
            }
            met = true;
            inside = true;
        } else if let Some(what) = unsupported(&expr.kind) {
            return Err(Error::Unsupported {
                what,
                span: Some(expr.span),
            });
        }
        // The operands, pushed so that the first written is taken first.
        let at = stack.len();
        let mut push = |e: &'e Expr| stack.push((Walked::Expr(e), inside));
        match &expr.kind {
            ExprKind::Unary { operand, .. } => push(operand),
            ExprKind::Binary { left, right, .. } => {
                push(left);
                push(right);
            }
            ExprKind::Logical { operands, .. } => operands.iter().for_each(push),
            ExprKind::Cast { expr, .. }
            | ExprKind::Collate { expr, .. }
            | ExprKind::IsNull { expr, .. }
            | ExprKind::IsBoolean { expr, .. } => push(expr),
            ExprKind::InList { expr, list, .. } => {
                push(expr);
                list.iter().for_each(push);
            }
            ExprKind::Between {
                expr, low, high, ..
            } => {
                push(expr);
                push(low);
                push(high);
            }
            ExprKind::Function {
                args: FunctionArgs::List(args),
                ..
            } => args.iter().for_each(push),
            ExprKind::Like {
                expr,
                pattern,
                escape,
                ..
            } => {
                push(expr);
                push(pattern);
                if let Some(escape) = escape {
                    push(escape);
                }
            }
            ExprKind::Subquery(query) | ExprKind::Exists(query) => {
                stack.push((Walked::Query(query), inside));
            }
            ExprKind::InSubquery { expr, subquery, .. }
            | ExprKind::Quantified {
                left: expr,
                subquery,
                ..
            } => {
                push(expr);
                stack.push((Walked::Query(subquery), inside));
            }
            _ => {}
        }
        stack[at..].reverse();
    }
    Ok(met)
}

/// What is refused of a form of expression, or `None` for one the layer runs. A call
/// passes, for the binder: a scalar function's, an aggregate's (which the walk places)
/// and a name the table lacks.
fn unsupported(kind: &ExprKind) -> Option<&'static str> {
    Some(match kind {
        ExprKind::Regexp { .. } => "REGEXP",
        _ => return None,
    })
}

/// Whether `name` is an aggregate's in the table of functions, by the rule of names.
fn is_aggregate(name: &sqlparse::ast::Ident) -> bool {
    let aggregates = FUNCTIONS
        .iter()
        .filter(|(_, named)| matches!(named, Named::Aggregate(_)))
        .map(|(name, _)| *name);
    // No two names of the table differ only in case, so none is ambiguous.
    matches!(names::find(name, aggregates), Ok(Some(_)))
}

/// A bound expression, its type (`None` for an untyped NULL) and where its collation
/// came from (`None` for no collation: a string, a parameter, a cast, an operand that
/// is not TEXT). `Clone`, for an alias, whose item's is copied where it is named.
#[derive(Debug, Clone)]
pub(in crate::sql) struct Typed {
    pub(in crate::sql) bound: Box<Bound>,
    pub(in crate::sql) ty: Option<Type>,
    collation: Option<Box<Origin>>,
}

/// Where a TEXT operand's collation comes from, for the comparison above it.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) enum Origin {
    /// The operand is a column: its collation.
    Column(String),
    /// `expr COLLATE name`: the stored name, and the span of the name as written.
    Written { name: String, span: Span },
}

impl Typed {
    fn new(bound: Bound, ty: Option<Type>) -> Self {
        Self {
            bound: Box::new(bound),
            ty,
            collation: None,
        }
    }

    /// Where its collation comes from, for a TEXT value: `None` for no collation.
    pub(in crate::sql) fn origin(&self) -> Option<Origin> {
        self.collation.as_deref().cloned()
    }

    /// The collation a sort key of this value is compared by: the comparison's rule
    /// with one operand (`docs/sql-order-limit-plan.md`, section 3). For TEXT a written
    /// `COLLATE`, else the column's own if the value is a column, else `binary`;
    /// `None` for any other type. One the handle lacks is [`NameError::NoCollation`],
    /// at `span`, the sort key's.
    pub(in crate::sql) fn key_collation(
        &self,
        collations: &Collations,
        span: Span,
    ) -> Result<Option<String>, Error> {
        if self.ty != Some(Type::Text) {
            return Ok(None);
        }
        let name = match self.collation.as_deref() {
            Some(Origin::Written { name, .. } | Origin::Column(name)) => name.as_str(),
            None => DEFAULT_COLLATION,
        };
        if !collations.contains(name) {
            return Err(Error::name(NameError::NoCollation, name, span));
        }
        Ok(Some(name.to_string()))
    }
}

/// What binding a form gives.
type Bind = Fails<Typed>;

/// A select item named with `AS`, as a `GROUP BY`, a `HAVING` or a sort key can name
/// it: the alias as written, the item bound (its type and its collation kept), and
/// whether it holds an aggregate, so that it reads a group row and not a source row.
pub(in crate::sql) struct Alias {
    pub(in crate::sql) name: Ident,
    pub(in crate::sql) typed: Typed,
    pub(in crate::sql) aggregate: bool,
}

/// The select item `name` names by its alias, by the rule of names: an alias spelled as
/// written is taken, else, unquoted, one that matches without regard to ASCII case;
/// several of either are [`NameError::Ambiguous`], at the name.
pub(in crate::sql) fn alias_of<'a>(
    name: &Ident,
    aliases: &'a [Alias],
) -> Result<Option<&'a Alias>, Error> {
    Ok(alias_index(name, aliases)?.map(|i| &aliases[i]))
}

/// [`alias_of`], as the place of the alias among `aliases`.
fn alias_index(name: &Ident, aliases: &[Alias]) -> Result<Option<usize>, Error> {
    let one = |matches: Vec<usize>| match matches.as_slice() {
        [] => Ok(None),
        [i] => Ok(Some(*i)),
        _ => Err(Error::name(NameError::Ambiguous, &name.name, name.span)),
    };
    let exact: Vec<usize> = (aliases.iter().enumerate())
        .filter(|(_, a)| a.name.name == name.name)
        .map(|(i, _)| i)
        .collect();
    if !exact.is_empty() || name.quoted {
        return one(exact);
    }
    one((aliases.iter().enumerate())
        .filter(|(_, a)| a.name.name.eq_ignore_ascii_case(&name.name))
        .map(|(i, _)| i)
        .collect())
}

/// The part of a query the binder binds next, which says what a call of an aggregate
/// and a bare name may find there (`docs/sql-aggregates-plan.md`, sections 8 to 10;
/// `docs/sql-subqueries-plan.md`, section 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::sql) enum Part {
    /// A select item: an aggregate, in an aggregate query, and no alias.
    Item,
    /// A `WHERE`: an alias after a column, of an item that holds no aggregate.
    Where,
    /// A `GROUP BY` key: an alias after a column, of an item that holds no aggregate.
    Key,
    /// A `HAVING` or a sort key: an aggregate, in an aggregate query, and an alias after
    /// a column.
    Having,
    /// A join's `ON` (`docs/sql-joins-plan.md`, section 5): as a `WHERE`, and only the
    /// sources [`Binder::see`] lets it see.
    On,
}

/// What a binder has around it (`docs/sql-subqueries-plan.md`, section 5): the
/// statement's uses, and for a subquery of an expression the query around it, which
/// finds a name the subquery's own scope does not have.
pub(in crate::sql) enum Around<'a> {
    /// Nothing: a statement's query or write, or a subquery in `FROM`, which sees
    /// nothing outside itself.
    Nothing(&'a mut Uses),
    /// The query around a subquery of an expression.
    Query(&'a mut dyn Enclosing),
}

impl<'a> From<&'a mut Uses> for Around<'a> {
    fn from(uses: &'a mut Uses) -> Self {
        Around::Nothing(uses)
    }
}

impl<'x> Around<'x> {
    /// The same, for a binder that lives for less: a binder's lifetime is its columns',
    /// which are made after what is around it.
    fn shorten<'s>(self) -> Around<'s>
    where
        'x: 's,
    {
        match self {
            Around::Nothing(uses) => Around::Nothing(uses),
            Around::Query(enclosing) => Around::Query(enclosing),
        }
    }

    /// The statement's uses.
    pub(in crate::sql) fn uses(&mut self) -> &mut Uses {
        match self {
            Around::Nothing(uses) => uses,
            Around::Query(enclosing) => enclosing.uses(),
        }
    }
}

/// The query around a subquery, as the subquery's binder sees it.
pub(in crate::sql) trait Enclosing {
    /// The statement's uses.
    fn uses(&mut self) -> &mut Uses;

    /// What `table.name`, or a bare `name`, written in the subquery's place finds in
    /// the queries around it, the nearest first: a captured value, bound and typed
    /// with the type and the collation of what it found; `None` where no query has it.
    fn capture(&mut self, table: Option<&Ident>, name: &Ident) -> Fails<Option<Typed>>;
}

/// What plans a subquery of an expression: the planner, which the binder is given as a
/// trait object, so that it stays not generic.
pub(in crate::sql) trait Plans {
    /// Plans `query`, whose names not found in it are looked for through `around`.
    fn subquery(&self, query: &Query, around: &mut dyn Enclosing) -> Result<Planned, Error>;
}

/// What plans no subquery: for a binder a test makes by hand.
#[cfg(test)]
pub(in crate::sql) struct NoSubqueries;

#[cfg(test)]
impl Plans for NoSubqueries {
    fn subquery(&self, _: &Query, _: &mut dyn Enclosing) -> Result<Planned, Error> {
        Err(Error::Unsupported {
            what: "a subquery",
            span: None,
        })
    }
}

/// What a name finds in one query's scope.
enum Resolved {
    /// A column of its sources, at this position.
    Column(usize),
    /// A select item's alias, at this place among its aliases.
    Alias(usize),
    /// A name of a query around it, bound to a captured value.
    Outer(Typed),
    /// Nothing: the error of the name in this scope.
    Nothing(Box<Error>),
}

/// The binder of the query around a subquery, as the subquery's binder sees it, and the
/// values the subquery captures, each once.
struct Capturing<'b, 'p> {
    binder: &'b mut Binder<'p>,
    captures: Vec<Capture>,
    /// What each capture is: a column's position, an alias's place, or a captured
    /// value's number, by its kind.
    keys: Vec<(u8, usize)>,
}

impl Enclosing for Capturing<'_, '_> {
    fn uses(&mut self) -> &mut Uses {
        self.binder.around.uses()
    }

    fn capture(&mut self, table: Option<&Ident>, name: &Ident) -> Fails<Option<Typed>> {
        let (key, capture, mut typed) = match self.binder.resolve(table, name)? {
            Resolved::Column(i) => ((0, i), Capture::Column(i), self.binder.column_typed(i)),
            Resolved::Alias(i) => {
                let typed = self.binder.aliases[i].typed.clone();
                ((1, i), Capture::Alias((*typed.bound).clone()), typed)
            }
            Resolved::Outer(typed) => {
                let Bound::Outer(j) = *typed.bound else {
                    unreachable!("a name of a query further out is a captured value");
                };
                ((2, j), Capture::Outer(j), typed)
            }
            Resolved::Nothing(_) => return Ok(None),
        };
        let k = match self.keys.iter().position(|k| *k == key) {
            Some(k) => k,
            None => {
                self.keys.push(key);
                self.captures.push(capture);
                self.keys.len() - 1
            }
        };
        typed.bound = Box::new(Bound::Outer(k));
        Ok(Some(typed))
    }
}

/// A source of a query as names find it: the name it goes by (its alias, or else its
/// stored name), where its columns start among the columns bound against, and how many
/// it has.
#[derive(Debug, Clone, Copy)]
pub(in crate::sql) struct Scope<'a> {
    pub(in crate::sql) goes_by: &'a str,
    pub(in crate::sql) start: usize,
    pub(in crate::sql) len: usize,
}

/// What expressions are bound against: the sources' columns side by side in the order
/// written, the name each source goes by, the collations of the handle, and the values
/// of the parameters; for a query, its aliased items; for an aggregate query, the
/// aggregates bound so far.
pub(in crate::sql) struct Binder<'a> {
    collations: &'a Collations,
    columns: &'a [Column],
    /// The sources, in the order written: one for a query on one table.
    sources: Vec<Scope<'a>>,
    /// How many of them, from the first, the part bound now sees: all but in an `ON`.
    seen: usize,
    params: &'a Params,
    /// The statement's uses, and the query around a subquery.
    around: Around<'a>,
    /// What plans a subquery met in an expression.
    planner: &'a dyn Plans,
    /// Whether a name not found here is looked for in the query around: not in a
    /// `LIMIT` or an `OFFSET`.
    outward: bool,
    /// The refusal of an alias that holds an aggregate in the part bound now, where none
    /// may stand.
    refusal: &'static str,
    /// The aggregates, in the order bound; `None` for a query that groups nothing.
    aggregates: Option<Vec<Aggregate>>,
    /// The aliased select items.
    aliases: Vec<Alias>,
    /// Whether an aggregate may be bound in the part bound now.
    may_aggregate: bool,
    /// Whether a bare name that is no column finds an alias in the part bound now.
    may_alias: bool,
    /// Whether the binder is inside an aggregate's argument.
    inside: bool,
}

impl<'a> Binder<'a> {
    /// A binder for one source, whose `columns` go by the name `goes_by`, with `around`
    /// it, subqueries planned by `planner`.
    pub(in crate::sql) fn new<'x: 'a>(
        collations: &'a Collations,
        columns: &'a [Column],
        goes_by: &'a str,
        params: &'a Params,
        around: impl Into<Around<'x>>,
        planner: &'a dyn Plans,
    ) -> Self {
        let scope = Scope {
            goes_by,
            start: 0,
            len: columns.len(),
        };
        Self::joined(collations, columns, vec![scope], params, around, planner)
    }

    /// A binder for several sources (`docs/sql-joins-plan.md`, section 4): `columns`,
    /// theirs side by side in the order written, and each source's scope in it. Every
    /// part sees every source until [`Self::see`] says otherwise.
    pub(in crate::sql) fn joined<'x: 'a>(
        collations: &'a Collations,
        columns: &'a [Column],
        sources: Vec<Scope<'a>>,
        params: &'a Params,
        around: impl Into<Around<'x>>,
        planner: &'a dyn Plans,
    ) -> Self {
        let seen = sources.len();
        Self {
            collations,
            columns,
            sources,
            seen,
            params,
            around: around.into().shorten(),
            planner,
            outward: true,
            refusal: OUTSIDE,
            aggregates: None,
            aliases: Vec::new(),
            may_aggregate: false,
            may_alias: false,
            inside: false,
        }
    }

    /// Lets the part bound next see the first `n` sources written: an `ON` sees those
    /// written before its table, and its table.
    pub(in crate::sql) fn see(&mut self, n: usize) {
        self.seen = n.min(self.sources.len());
    }

    /// The binder for what names no column, a `LIMIT` and its `OFFSET`: the same names
    /// to go by, collations and parameters, and no columns, aggregate or alias, of its
    /// own query or of one around it.
    pub(in crate::sql) fn without_columns(self) -> Self {
        let sources = (self.sources.iter())
            .map(|s| Scope {
                start: 0,
                len: 0,
                ..*s
            })
            .collect();
        Self {
            columns: &[],
            sources,
            seen: self.sources.len(),
            aggregates: None,
            aliases: Vec::new(),
            may_aggregate: false,
            may_alias: false,
            outward: false,
            ..self
        }
    }

    /// Makes the query an aggregate query: an aggregate is bound where its [`Part`]
    /// lets one stand.
    pub(in crate::sql) fn grouping(&mut self) {
        self.aggregates = Some(Vec::new());
    }

    /// Says which part of the query is bound next.
    pub(in crate::sql) fn part(&mut self, part: Part) {
        let grouping = self.aggregates.is_some();
        (self.may_aggregate, self.may_alias, self.refusal) = match part {
            Part::Item => (grouping, false, OUTSIDE),
            Part::Where => (false, true, IN_WHERE),
            Part::On | Part::Key => (false, true, OUTSIDE),
            Part::Having => (grouping, true, OUTSIDE),
        };
    }

    /// Keeps an aliased select item, for the parts that name one.
    pub(in crate::sql) fn push_alias(&mut self, alias: Alias) {
        self.aliases.push(alias);
    }

    /// The aliased select items kept.
    pub(in crate::sql) fn aliases(&self) -> &[Alias] {
        &self.aliases
    }

    /// How many aggregates have been bound.
    pub(in crate::sql) fn aggregate_count(&self) -> usize {
        self.aggregates.as_ref().map_or(0, Vec::len)
    }

    /// The aggregates bound, in the order bound; none for a query that groups nothing.
    pub(in crate::sql) fn take_aggregates(&mut self) -> Vec<Aggregate> {
        self.aggregates
            .as_mut()
            .map(std::mem::take)
            .unwrap_or_default()
    }

    /// Binds `expr`, which [`check_supported`] has let through.
    pub(in crate::sql) fn bind(&mut self, expr: &Expr) -> Bind {
        let form: fn(&mut Self, &Expr) -> Bind = match &expr.kind {
            ExprKind::Null
            | ExprKind::Boolean(_)
            | ExprKind::Integer(_)
            | ExprKind::Decimal(_)
            | ExprKind::String(_)
            | ExprKind::Blob(_) => Self::literal,
            ExprKind::Parameter(_) => Self::parameter,
            ExprKind::Column { .. } => Self::column,
            ExprKind::Unary { .. } => Self::unary,
            ExprKind::Binary { .. } => Self::binary,
            ExprKind::Logical { .. } => Self::logical,
            ExprKind::Cast { .. } => Self::cast,
            ExprKind::InList { .. } => Self::in_list,
            ExprKind::Between { .. } => Self::between,
            ExprKind::Collate { .. } => Self::collate,
            ExprKind::IsNull { .. } => Self::is_null,
            ExprKind::IsBoolean { .. } => Self::is_boolean,
            ExprKind::Function { .. } => Self::call,
            ExprKind::Like { .. } => Self::like,
            ExprKind::Subquery(_) => Self::scalar,
            ExprKind::Exists(_) => Self::exists,
            ExprKind::InSubquery { .. } => Self::in_subquery,
            ExprKind::Quantified { .. } => Self::quantified,
            ExprKind::Regexp { .. } => Self::refused,
        };
        form(self, expr)
    }

    /// A literal's value and type.
    fn literal(&mut self, expr: &Expr) -> Bind {
        let value = match &expr.kind {
            ExprKind::Boolean(b) => Value::Boolean(*b),
            ExprKind::Integer(i) => Value::Integer(*i),
            ExprKind::Decimal(f) => Value::Real(*f),
            ExprKind::String(s) => Value::text(s.as_str()),
            ExprKind::Blob(b) => Value::blob(b.as_slice()),
            _ => Value::Null,
        };
        let ty = value.type_of();
        Ok(Typed::new(Bound::Const(value), ty))
    }

    fn parameter(&mut self, expr: &Expr) -> Bind {
        let ExprKind::Parameter(parameter) = &expr.kind else {
            unreachable!("parameter() is given a parameter");
        };
        let params = self.params;
        let value = params.value(self.around.uses(), parameter, expr.span)?;
        let ty = value.type_of();
        Ok(Typed::new(Bound::Const(value), ty))
    }

    fn column(&mut self, expr: &Expr) -> Bind {
        let ExprKind::Column { table, name } = &expr.kind else {
            unreachable!("column() is given a column");
        };
        match self.resolve(table.as_ref(), name)? {
            Resolved::Column(i) => Ok(self.column_typed(i)),
            Resolved::Alias(i) => Ok(self.aliases[i].typed.clone()),
            Resolved::Outer(typed) => Ok(typed),
            Resolved::Nothing(err) => Err(err),
        }
    }

    /// The column at position `i`, typed, a TEXT one with its collation: a stored
    /// table's TEXT column always has one, and a subquery's in `FROM` has its item's, or
    /// none (`docs/sql-subqueries-plan.md`, section 10), when it compares as the other
    /// operand says, or as `binary`.
    fn column_typed(&self, i: usize) -> Typed {
        let column = &self.columns[i];
        let mut typed = Typed::new(Bound::Column(i), Some(column.ty()));
        if column.ty() == Type::Text
            && let Some(collation) = column.collation()
        {
            typed.collation = Some(Box::new(Origin::Column(collation.to_string())));
        }
        typed
    }

    /// What `table.name` or a bare `name` finds (`docs/sql-subqueries-plan.md`, section
    /// 5): a column of the sources the part sees; for a bare name that is none, an alias
    /// where the part finds one; then, for a bare name that is no column or alias here or
    /// a qualifier no source goes by, what the query around it finds, outwards. A name of
    /// two columns, or two aliases, is [`NameError::Ambiguous`], and `t.c` where `t` is
    /// here and `c` is not is [`NameError::NoColumn`]: neither is passed outwards, nor is
    /// a name in an `ON` that a source written after it has ([`Self::later_has`]). Apart
    /// from [`Self::column`], and not inlined, so that its frame stays as it was.
    #[inline(never)]
    fn resolve(&mut self, table: Option<&Ident>, name: &Ident) -> Fails<Resolved> {
        let err = match self.position(table, name) {
            Ok(i) => return Ok(Resolved::Column(i)),
            Err(err) => err,
        };
        let passes = matches!(
            (&err, table),
            (
                Error::Name {
                    kind: NameError::NoColumn,
                    ..
                },
                None,
            ) | (
                Error::Name {
                    kind: NameError::NoTable,
                    ..
                },
                Some(_),
            )
        );
        if !passes {
            return Err(Box::new(err));
        }
        if table.is_none()
            && self.may_alias
            && let Some(i) = alias_index(name, &self.aliases)?
        {
            if self.aliases[i].aggregate && !self.may_aggregate {
                let what = if self.inside { INSIDE } else { self.refusal };
                return Err(invalid(what, name.span));
            }
            return Ok(Resolved::Alias(i));
        }
        if self.outward
            && !self.later_has(table, name)
            && let Around::Query(enclosing) = &mut self.around
            && let Some(typed) = enclosing.capture(table, name)?
        {
            return Ok(Resolved::Outer(typed));
        }
        Ok(Resolved::Nothing(Box::new(err)))
    }

    /// Whether a source written after those an `ON` sees has what `table.name` or a bare
    /// `name` names: the qualifier is the name it goes by, or the name a column of it.
    /// Such a name is its own query's, which the `ON` cannot see, and is not looked for
    /// outside, so that in a subquery it is the error it is in a query of its own (the
    /// user's decision of 26 November 2026, `docs/sql-subqueries-plan.md`, "The review").
    /// Apart from [`Self::resolve`], and not inlined, so that its frame stays as it was.
    #[inline(never)]
    fn later_has(&self, table: Option<&Ident>, name: &Ident) -> bool {
        let later = &self.sources[self.seen..];
        let (Some(first), Some(last)) = (later.first(), later.last()) else {
            return false;
        };
        match table {
            Some(table) => names::qualifier(table, later.iter().map(|s| s.goes_by)).is_ok(),
            None => {
                let columns = &self.columns[first.start..last.start + last.len];
                !matches!(
                    names::column_among(columns, name),
                    Err(Error::Name {
                        kind: NameError::NoColumn,
                        ..
                    })
                )
            }
        }
    }

    /// The position among the columns of the column `table.name` or a bare `name` names
    /// (`docs/sql-joins-plan.md`, section 4), among the sources the part sees: a
    /// qualifier finds its source by the names they go by ([`NameError::NoTable`]), and
    /// the name a column of it; a bare name finds a column among all of theirs. Apart
    /// from [`Self::column`], and not inlined, so that its frame stays as it was.
    #[inline(never)]
    fn position(&self, table: Option<&Ident>, name: &Ident) -> Result<usize, Error> {
        let seen = &self.sources[..self.seen];
        match table {
            Some(table) => {
                let s = names::qualifier(table, seen.iter().map(|s| s.goes_by))?;
                let scope = seen[s];
                let columns = &self.columns[scope.start..scope.start + scope.len];
                // A subquery in `FROM` can have two columns of one name: `Ambiguous`.
                Ok(scope.start + names::column_among(columns, name)?)
            }
            None => {
                let end = seen.last().map_or(0, |s| s.start + s.len);
                names::column_among(&self.columns[..end], name)
            }
        }
    }

    fn unary(&mut self, expr: &Expr) -> Bind {
        let ExprKind::Unary { op, operand } = &expr.kind else {
            unreachable!("unary() is given a unary operator");
        };
        let typed = self.bind(operand)?;
        let (bound, ty) = match op {
            UnaryOp::Not => {
                check(&typed, is_boolean, "`NOT` takes a BOOLEAN", operand.span)?;
                (Bound::Not(typed.bound), Some(Type::Boolean))
            }
            UnaryOp::Negate => {
                check(&typed, is_number, "`-` takes a number", operand.span)?;
                let bound = Bound::Negate {
                    operand: typed.bound,
                    span: expr.span,
                };
                (bound, typed.ty)
            }
        };
        Ok(self.fold(bound, ty))
    }

    fn binary(&mut self, expr: &Expr) -> Bind {
        let ExprKind::Binary { op, .. } = &expr.kind else {
            unreachable!("binary() is given a binary operator");
        };
        match op {
            BinaryOp::Eq
            | BinaryOp::NotEq
            | BinaryOp::Lt
            | BinaryOp::LtEq
            | BinaryOp::Gt
            | BinaryOp::GtEq => self.compare(expr),
            BinaryOp::Add | BinaryOp::Subtract | BinaryOp::Multiply | BinaryOp::Divide => {
                self.arithmetic(expr)
            }
        }
    }

    fn compare(&mut self, expr: &Expr) -> Bind {
        let ExprKind::Binary { left, op, right } = &expr.kind else {
            unreachable!("compare() is given a binary operator");
        };
        let (op, what) = comparison(*op);
        let l = self.bind(left)?;
        let r = self.bind(right)?;
        let by = self.by(&l, &r, what, expr.span)?;
        let bound = Bound::Compare {
            op,
            left: l.bound,
            right: r.bound,
            by,
            span: expr.span,
        };
        Ok(self.fold(bound, Some(Type::Boolean)))
    }

    fn arithmetic(&mut self, expr: &Expr) -> Bind {
        let ExprKind::Binary { left, op, right } = &expr.kind else {
            unreachable!("arithmetic() is given a binary operator");
        };
        let (op, what) = match op {
            BinaryOp::Add => (ArithmeticOp::Add, "`+` takes two numbers"),
            BinaryOp::Subtract => (ArithmeticOp::Subtract, "`-` takes two numbers"),
            BinaryOp::Multiply => (ArithmeticOp::Multiply, "`*` takes two numbers"),
            _ => (ArithmeticOp::Divide, "`/` takes two numbers"),
        };
        let l = self.bind(left)?;
        check(&l, is_number, what, left.span)?;
        let r = self.bind(right)?;
        check(&r, is_number, what, right.span)?;
        let ty = match (l.ty, r.ty) {
            (Some(Type::Real), _) | (_, Some(Type::Real)) => Some(Type::Real),
            (Some(Type::Integer), _) | (_, Some(Type::Integer)) => Some(Type::Integer),
            _ => None,
        };
        let bound = Bound::Arithmetic {
            op,
            left: l.bound,
            right: r.bound,
            span: expr.span,
        };
        Ok(self.fold(bound, ty))
    }

    fn logical(&mut self, expr: &Expr) -> Bind {
        let ExprKind::Logical { op, operands } = &expr.kind else {
            unreachable!("logical() is given AND or OR");
        };
        let what = match op {
            sqlparse::ast::LogicalOp::And => "`AND` takes BOOLEANs",
            sqlparse::ast::LogicalOp::Or => "`OR` takes BOOLEANs",
        };
        let mut bound = Vec::with_capacity(operands.len());
        for operand in operands {
            let typed = self.bind(operand)?;
            check(&typed, is_boolean, what, operand.span)?;
            bound.push(*typed.bound);
        }
        let bound = Bound::Logical {
            op: *op,
            operands: bound,
        };
        Ok(self.fold(bound, Some(Type::Boolean)))
    }

    fn cast(&mut self, expr: &Expr) -> Bind {
        let ExprKind::Cast {
            expr: operand,
            data_type,
        } = &expr.kind
        else {
            unreachable!("cast() is given a cast");
        };
        let typed = self.bind(operand)?;
        let to = match data_type {
            DataType::Integer => Type::Integer,
            DataType::Real => Type::Real,
            DataType::Text => Type::Text,
            DataType::Blob => Type::Blob,
            DataType::Boolean => Type::Boolean,
        };
        if let Err(what) = cast::check(typed.ty, to) {
            return Err(Box::new(Error::Type {
                what,
                found: vec![typed.ty],
                span: operand.span,
            }));
        }
        let bound = Bound::Cast {
            operand: typed.bound,
            to,
            span: expr.span,
        };
        Ok(self.fold(bound, Some(to)))
    }

    fn in_list(&mut self, expr: &Expr) -> Bind {
        let ExprKind::InList {
            expr: operand,
            list,
            negated,
        } = &expr.kind
        else {
            unreachable!("in_list() is given an IN list");
        };
        let x = self.bind(operand)?;
        let mut bound = Vec::with_capacity(list.len());
        for element in list {
            let e = self.bind(element)?;
            let by = self.by(&x, &e, "`IN` takes values of one type", expr.span)?;
            bound.push((*e.bound, by));
        }
        let bound = Bound::In {
            operand: x.bound,
            list: bound,
            negated: *negated,
            span: expr.span,
        };
        Ok(self.fold(bound, Some(Type::Boolean)))
    }

    fn between(&mut self, expr: &Expr) -> Bind {
        let ExprKind::Between {
            expr: operand,
            low,
            high,
            negated,
        } = &expr.kind
        else {
            unreachable!("between() is given a BETWEEN");
        };
        let what = "`BETWEEN` takes values of one type";
        let x = self.bind(operand)?;
        let lo = self.bind(low)?;
        let by_low = self.by(&x, &lo, what, expr.span)?;
        let hi = self.bind(high)?;
        let by_high = self.by(&x, &hi, what, expr.span)?;
        let bound = Bound::Between {
            operand: x.bound,
            low: lo.bound,
            high: hi.bound,
            negated: *negated,
            by: Box::new([by_low, by_high]),
            span: expr.span,
        };
        Ok(self.fold(bound, Some(Type::Boolean)))
    }

    /// `operand COLLATE name`: no node of its own, a collation for the comparison
    /// above it, and TEXT, of an untyped NULL too.
    fn collate(&mut self, expr: &Expr) -> Bind {
        let ExprKind::Collate {
            expr: operand,
            collation,
        } = &expr.kind
        else {
            unreachable!("collate() is given a COLLATE");
        };
        let typed = self.bind(operand)?;
        check(&typed, is_text, "`COLLATE` takes TEXT", operand.span)?;
        let name = names::collation_in(self.collations, collation)?;
        Ok(Typed {
            bound: typed.bound,
            ty: Some(Type::Text),
            collation: Some(Box::new(Origin::Written {
                name,
                span: collation.span,
            })),
        })
    }

    fn is_null(&mut self, expr: &Expr) -> Bind {
        let ExprKind::IsNull {
            expr: operand,
            negated,
        } = &expr.kind
        else {
            unreachable!("is_null() is given IS NULL");
        };
        let typed = self.bind(operand)?;
        let bound = Bound::IsNull {
            operand: typed.bound,
            negated: *negated,
        };
        Ok(self.fold(bound, Some(Type::Boolean)))
    }

    fn is_boolean(&mut self, expr: &Expr) -> Bind {
        let ExprKind::IsBoolean {
            expr: operand,
            value,
            negated,
        } = &expr.kind
        else {
            unreachable!("is_boolean() is given IS TRUE or IS FALSE");
        };
        let typed = self.bind(operand)?;
        let what = "`IS TRUE` and `IS FALSE` take a BOOLEAN";
        check(&typed, is_boolean, what, operand.span)?;
        let bound = Bound::IsBoolean {
            operand: typed.bound,
            value: *value,
            negated: *negated,
        };
        Ok(self.fold(bound, Some(Type::Boolean)))
    }

    /// A call of a scalar function (`docs/sql-functions-plan.md`, section 3): its name,
    /// then `*`, `DISTINCT` and the number of arguments, all before any argument is
    /// bound; then each argument bound and its type checked from left to right, as
    /// soon as it is known. Its result has no collation. A call of an aggregate is
    /// bound by [`Self::aggregate`].
    fn call(&mut self, expr: &Expr) -> Bind {
        let ExprKind::Function {
            name,
            distinct,
            args,
        } = &expr.kind
        else {
            unreachable!("call() is given a call");
        };
        let function = match names::function(name)? {
            Named::Scalar(function) => function,
            Named::Aggregate(function) => return self.aggregate(expr, function),
        };
        let FunctionArgs::List(args) = args else {
            return Err(invalid(
                "`*` as the argument of a function that is not `count`",
                expr.span,
            ));
        };
        if *distinct {
            return Err(invalid(
                "`DISTINCT` in a function that is not an aggregate",
                expr.span,
            ));
        }
        let spec = function.spec();
        if args.len() < spec.min || spec.max.is_some_and(|max| args.len() > max) {
            return Err(invalid(spec.count, expr.span));
        }
        let mut typed: Vec<Typed> = Vec::with_capacity(args.len());
        let mut by = None;
        for (i, arg) in args.iter().enumerate() {
            let t = self.bind(arg)?;
            match function.takes(i) {
                // `coalesce`: of the type of the typed arguments before it.
                Takes::Agreeing => {
                    let agreed = typed.iter().find_map(|t| t.ty);
                    if let (Some(agreed), Some(ty)) = (agreed, t.ty)
                        && agreed != ty
                    {
                        return Err(Box::new(Error::Type {
                            what: spec.types,
                            found: vec![Some(agreed), Some(ty)],
                            span: expr.span,
                        }));
                    }
                }
                // `nullif`: the second compared with the first, as `=` compares.
                Takes::Comparable => {
                    if let Some(first) = typed.first() {
                        by = Some(Box::new(self.by(first, &t, spec.types, expr.span)?));
                    }
                }
                takes => {
                    if let Some(ty) = t.ty
                        && !takes.holds(ty)
                    {
                        return Err(Box::new(Error::Type {
                            what: spec.types,
                            found: vec![t.ty],
                            span: arg.span,
                        }));
                    }
                }
            }
            typed.push(t);
        }
        let types: Vec<Option<Type>> = typed.iter().map(|t| t.ty).collect();
        let bound = Bound::Call {
            function,
            args: typed.into_iter().map(|t| *t.bound).collect(),
            by,
            span: expr.span,
        };
        Ok(self.fold(bound, function.result(&types)))
    }

    /// A call of an aggregate (`docs/sql-aggregates-plan.md`, sections 4 and 8): `*`
    /// and the number of arguments, at the call; then its argument, bound against the
    /// source's columns alone with no aggregate in it, its type and, where its values
    /// are compared, its collation, at the argument. It is pushed to the list, and
    /// stands for the position after the source's columns and the aggregates before it,
    /// with the aggregate's type and no collation. It is never folded.
    fn aggregate(&mut self, expr: &Expr, function: AggregateFn) -> Bind {
        let ExprKind::Function { distinct, args, .. } = &expr.kind else {
            unreachable!("aggregate() is given a call");
        };
        if !self.may_aggregate {
            // The walk refuses an aggregate where none may stand, before the binder.
            let what = if self.inside { INSIDE } else { OUTSIDE };
            return Err(invalid(what, expr.span));
        }
        let arg = match args {
            FunctionArgs::Wildcard if function == AggregateFn::Count => None,
            FunctionArgs::Wildcard => {
                return Err(invalid(
                    "`*` as the argument of a function that is not `count`",
                    expr.span,
                ));
            }
            FunctionArgs::List(args) if args.len() == 1 => Some(&args[0]),
            FunctionArgs::List(_) => return Err(invalid(function.count_text(), expr.span)),
        };
        let (arg, ty, collation) = match arg {
            None => (None, None, None),
            Some(arg) => {
                let outer = (self.may_aggregate, self.inside);
                (self.may_aggregate, self.inside) = (false, true);
                let typed = self.bind(arg);
                (self.may_aggregate, self.inside) = outer;
                let typed = typed?;
                if typed.bound.columns().is_empty() && typed.bound.reads_outer() {
                    return Err(invalid(ONLY_AROUND, expr.span));
                }
                if let Some(ty) = typed.ty
                    && let Err(what) = function.takes(ty)
                {
                    return Err(Box::new(Error::Type {
                        what,
                        found: vec![typed.ty],
                        span: arg.span,
                    }));
                }
                let collation = if function.orders() || *distinct {
                    typed.key_collation(self.collations, arg.span)?
                } else {
                    None
                };
                (Some(*typed.bound), typed.ty, collation)
            }
        };
        let aggregates = self
            .aggregates
            .as_mut()
            .expect("an aggregate may stand only in an aggregate query");
        let at = self.columns.len() + aggregates.len();
        aggregates.push(Aggregate {
            function,
            arg,
            distinct: *distinct,
            collation,
            span: expr.span,
        });
        Ok(Typed::new(Bound::Column(at), function.result(ty)))
    }

    /// `value [NOT] LIKE pattern [ESCAPE escape]` (`docs/sql-functions-plan.md`, sections
    /// 8 and 11): each of the three bound and checked TEXT or an untyped NULL, from left
    /// to right, and then the collation found from the value and the pattern as a
    /// comparison's is. A pattern and an escape that are constants are read now, if they
    /// read; one that does not is left to fail at a row.
    fn like(&mut self, expr: &Expr) -> Bind {
        let ExprKind::Like {
            expr: value,
            pattern,
            escape,
            negated,
        } = &expr.kind
        else {
            unreachable!("like() is given a LIKE");
        };
        let what = "`LIKE` takes TEXT";
        let v = self.bind(value)?;
        check(&v, is_text, what, value.span)?;
        let p = self.bind(pattern)?;
        check(&p, is_text, what, pattern.span)?;
        let escape = match escape {
            Some(escape) => {
                let e = self.bind(escape)?;
                check(&e, is_text, what, escape.span)?;
                Some(e.bound)
            }
            None => None,
        };
        let collation = self.collation(&v, &p, expr.span)?;
        let bound = Bound::Like {
            value: v.bound,
            pattern: Box::new(Pattern::of(p.bound, escape)),
            negated: *negated,
            collation,
            span: expr.span,
        };
        Ok(self.fold(bound, Some(Type::Boolean)))
    }

    /// Plans `query`, a subquery of an expression, with this binder as the query around
    /// it: its plan, and where each value it captures comes from.
    fn subquery(&mut self, query: &Query) -> Fails<(Planned, Vec<Capture>)> {
        let planner = self.planner;
        let mut capturing = Capturing {
            binder: self,
            captures: Vec::new(),
            keys: Vec::new(),
        };
        let planned = planner.subquery(query, &mut capturing)?;
        Ok((planned, capturing.captures))
    }

    /// A subquery of this binder's statement, numbered among them.
    fn numbered(&mut self, node: Node, captures: Vec<Capture>, span: Span) -> Box<Subquery> {
        let id = self.around.uses().next_subquery();
        Box::new(Subquery {
            id,
            node,
            captures,
            span,
        })
    }

    /// `(subquery)` as a value (`docs/sql-subqueries-plan.md`, section 4): one column,
    /// else [`Error::Invalid`] at the subquery, once it is planned; of its column's type,
    /// and with no collation. Never folded.
    fn scalar(&mut self, expr: &Expr) -> Bind {
        let ExprKind::Subquery(query) = &expr.kind else {
            unreachable!("scalar() is given a subquery");
        };
        let (planned, captures) = self.subquery(query)?;
        let output = planned.node.output();
        if output.len() != 1 {
            return Err(invalid(
                "a subquery of more than one column where a value stands",
                expr.span,
            ));
        }
        let ty = output[0].ty;
        let subquery = self.numbered(planned.node, captures, expr.span);
        Ok(Typed::new(Bound::Scalar(subquery), ty))
    }

    /// `EXISTS (subquery)`: BOOLEAN, its subquery of any number of columns, whose select
    /// items and sort keys are bound and typed and then left out of its plan, never
    /// evaluated (assumption 11): but for a `SELECT DISTINCT`, whose rows they decide.
    fn exists(&mut self, expr: &Expr) -> Bind {
        let ExprKind::Exists(query) = &expr.kind else {
            unreachable!("exists() is given EXISTS");
        };
        let (planned, captures) = self.subquery(query)?;
        let mut node = planned.node;
        if let Node::Query {
            output,
            order,
            distinct,
            ..
        }
        | Node::Join {
            output,
            order,
            distinct,
            ..
        } = &mut node
        {
            if distinct.is_none() {
                output.clear();
            }
            order.clear();
        }
        let subquery = self.numbered(node, captures, expr.span);
        Ok(Typed::new(Bound::Exists(subquery), Some(Type::Boolean)))
    }

    /// `x [NOT] IN (subquery)`: `x` bound, then the subquery, of one column, else
    /// [`Error::Invalid`] at the form; compared as `x = c` would be, `c` its select item,
    /// with the item's collation as a sort key of it takes it (assumption 12).
    fn in_subquery(&mut self, expr: &Expr) -> Bind {
        let ExprKind::InSubquery {
            expr: operand,
            subquery: query,
            negated,
        } = &expr.kind
        else {
            unreachable!("in_subquery() is given IN (subquery)");
        };
        let x = self.bind(operand)?;
        let (subquery, by) = self.compared(
            &x,
            query,
            "a subquery of more than one column after IN",
            "`IN` takes values of one type",
            expr.span,
        )?;
        let bound = Bound::InSubquery {
            operand: x.bound,
            subquery,
            by,
            negated: *negated,
            span: expr.span,
        };
        Ok(Typed::new(bound, Some(Type::Boolean)))
    }

    /// `x op ANY (subquery)`, `x op SOME (subquery)` or `x op ALL (subquery)`
    /// (`docs/sql-quantified-plan.md`, section 5): `x` bound, then the subquery, as for
    /// `IN`, of one column, else [`Error::Invalid`] at the form; compared as `x op c` would
    /// be, two types that do not compare the operator's own [`Error::Type`], at the form.
    /// `= ANY` is bound to the `IN` it is, and `<> ALL` to `NOT IN`; the other ten to
    /// [`Bound::Quantified`]. BOOLEAN, and never folded.
    fn quantified(&mut self, expr: &Expr) -> Bind {
        let ExprKind::Quantified {
            left: operand,
            op,
            quantifier,
            subquery: query,
        } = &expr.kind
        else {
            unreachable!("quantified() is given a quantified comparison");
        };
        let (op, what) = comparison(*op);
        let all = *quantifier == Quantifier::All;
        let x = self.bind(operand)?;
        let (subquery, by) = self.compared(
            &x,
            query,
            "a subquery of more than one column after ANY or ALL",
            what,
            expr.span,
        )?;
        let bound = quantified_bound(x.bound, op, all, subquery, by, expr.span);
        Ok(Typed::new(bound, Some(Type::Boolean)))
    }

    /// Plans `query`, the subquery of an `IN` or a quantified comparison whose operand is
    /// `x`: of one column, else `columns`, [`Error::Invalid`] at `span`, the form's; and
    /// how `x` compares with its column `c`, as `x = c` or `x op c` would (`what` the
    /// refusal of two types that do not compare, at `span`), with the item's collation
    /// as a sort key of it takes it (`docs/sql-subqueries-plan.md`, assumption 12).
    fn compared(
        &mut self,
        x: &Typed,
        query: &Query,
        columns: &'static str,
        what: &'static str,
        span: Span,
    ) -> Fails<(Box<Subquery>, By)> {
        let (planned, captures) = self.subquery(query)?;
        let output = planned.node.output();
        if output.len() != 1 {
            return Err(invalid(columns, span));
        }
        let c = Typed {
            bound: Box::new(Bound::Const(Value::Null)),
            ty: output[0].ty,
            collation: planned.origins[0].clone().map(Box::new),
        };
        let by = self.by(x, &c, what, span)?;
        let subquery = self.numbered(planned.node, captures, span);
        Ok((subquery, by))
    }

    /// A form the walk refuses, should the binder meet one.
    fn refused(&mut self, expr: &Expr) -> Bind {
        Err(Box::new(Error::Unsupported {
            what: unsupported(&expr.kind).unwrap_or("this form of expression"),
            span: Some(expr.span),
        }))
    }

    /// How `l` and `r` compare: two of one type by the index's order, TEXT by the
    /// collation rule; an INTEGER and a REAL as numbers; an untyped NULL with
    /// anything. Two other types are `what`, at `span`, the comparison's.
    fn by(&self, l: &Typed, r: &Typed, what: &'static str, span: Span) -> Fails<By> {
        match (l.ty, r.ty) {
            (Some(Type::Text), Some(Type::Text) | None) | (None, Some(Type::Text)) => {
                Ok(By::Index(Some(self.collation(l, r, span)?)))
            }
            (Some(a), Some(b)) if a == b => Ok(By::Index(None)),
            (Some(Type::Integer), Some(Type::Real)) | (Some(Type::Real), Some(Type::Integer)) => {
                Ok(By::Numbers)
            }
            (Some(_), Some(_)) => Err(Box::new(Error::Type {
                what,
                found: vec![l.ty, r.ty],
                span,
            })),
            _ => Ok(By::Index(None)),
        }
    }

    /// The collation of a TEXT comparison: a written one, two of which must be the
    /// same, else a column's, two of which must be the same, else `binary`.
    fn collation(&self, l: &Typed, r: &Typed, span: Span) -> Fails<String> {
        let (l, r) = (l.collation.as_deref(), r.collation.as_deref());
        let name: &str = match (l, r) {
            (
                Some(Origin::Written { name: a, .. }),
                Some(Origin::Written {
                    name: b,
                    span: second,
                }),
            ) => {
                if a != b {
                    return Err(Box::new(Error::Invalid {
                        what: "two collations written in one comparison",
                        span: *second,
                    }));
                }
                a
            }
            (Some(Origin::Written { name, .. }), _) | (_, Some(Origin::Written { name, .. })) => {
                name
            }
            (Some(Origin::Column(a)), Some(Origin::Column(b))) => {
                if a != b {
                    return Err(Box::new(Error::Invalid {
                        what: "two columns of different collations compared: write `COLLATE`",
                        span,
                    }));
                }
                a
            }
            (Some(Origin::Column(name)), _) | (_, Some(Origin::Column(name))) => name,
            (None, None) => DEFAULT_COLLATION,
        };
        if !self.collations.contains(name) {
            return Err(Box::new(Error::name(NameError::NoCollation, name, span)));
        }
        Ok(name.to_string())
    }

    /// `bound`, of type `ty`, folded to its value if its operands are constants and it
    /// evaluates; left as it is if it fails, to fail when a row reaches it.
    fn fold(&self, bound: Bound, ty: Option<Type>) -> Typed {
        let bound = if foldable(&bound) {
            match eval(&bound, &[], &Env::plain(self.collations)) {
                Ok(value) => Bound::Const(value.into_owned()),
                Err(_) => bound,
            }
        } else {
            bound
        };
        Typed::new(bound, ty)
    }
}

fn invalid(what: &'static str, span: Span) -> Box<Error> {
    Box::new(Error::Invalid { what, span })
}

/// The form `operand op ANY (subquery)` or, `all`, `ALL` is bound to: `InSubquery` for `=
/// ANY` and `<> ALL`, else `Quantified`. Apart from [`Binder::quantified`], and not
/// inlined, so that the frame of the binder's form, which is on the stack for each level
/// of a chain of them, holds none of the nodes made here.
#[inline(never)]
fn quantified_bound(
    operand: Box<Bound>,
    op: CompareOp,
    all: bool,
    subquery: Box<Subquery>,
    by: By,
    span: Span,
) -> Bound {
    match (op, all) {
        (CompareOp::Eq, false) | (CompareOp::NotEq, true) => Bound::InSubquery {
            operand,
            subquery,
            by,
            negated: all,
            span,
        },
        _ => Bound::Quantified {
            operand,
            rest: Box::new(super::Quantified {
                op,
                all,
                subquery,
                by,
                span,
            }),
        },
    }
}

/// The comparison `op`, one of the six, and the refusal of two values it does not
/// compare: a comparison's and a quantified comparison's.
fn comparison(op: BinaryOp) -> (CompareOp, &'static str) {
    match op {
        BinaryOp::Eq => (CompareOp::Eq, "`=` takes two values of one type"),
        BinaryOp::NotEq => (CompareOp::NotEq, "`<>` takes two values of one type"),
        BinaryOp::Lt => (CompareOp::Lt, "`<` takes two values of one type"),
        BinaryOp::LtEq => (CompareOp::LtEq, "`<=` takes two values of one type"),
        BinaryOp::Gt => (CompareOp::Gt, "`>` takes two values of one type"),
        _ => (CompareOp::GtEq, "`>=` takes two values of one type"),
    }
}

/// Refuses `typed` unless `ok` holds of its type, an untyped NULL always passing:
/// `what`, at `span`, the operand's.
fn check(typed: &Typed, ok: fn(Type) -> bool, what: &'static str, span: Span) -> Fails<()> {
    match typed.ty {
        Some(ty) if !ok(ty) => Err(Box::new(Error::Type {
            what,
            found: vec![typed.ty],
            span,
        })),
        _ => Ok(()),
    }
}

fn is_boolean(ty: Type) -> bool {
    ty == Type::Boolean
}

fn is_number(ty: Type) -> bool {
    matches!(ty, Type::Integer | Type::Real)
}

fn is_text(ty: Type) -> bool {
    ty == Type::Text
}

/// Whether every operand of `bound` is a constant, so that it can be folded. A
/// subquery is never folded.
fn foldable(bound: &Bound) -> bool {
    match bound {
        Bound::Const(_)
        | Bound::Column(_)
        | Bound::Outer(_)
        | Bound::Scalar(_)
        | Bound::Exists(_)
        | Bound::InSubquery { .. }
        | Bound::Quantified { .. } => false,
        Bound::Not(operand)
        | Bound::Negate { operand, .. }
        | Bound::IsNull { operand, .. }
        | Bound::IsBoolean { operand, .. }
        | Bound::Cast { operand, .. } => operand.is_const(),
        Bound::Logical { operands, .. } => operands.iter().all(Bound::is_const),
        Bound::Compare { left, right, .. } | Bound::Arithmetic { left, right, .. } => {
            left.is_const() && right.is_const()
        }
        Bound::Between {
            operand, low, high, ..
        } => operand.is_const() && low.is_const() && high.is_const(),
        Bound::In { operand, list, .. } => {
            operand.is_const() && list.iter().all(|(e, _)| e.is_const())
        }
        Bound::Call { args, .. } => args.iter().all(Bound::is_const),
        Bound::Like { value, pattern, .. } => {
            value.is_const()
                && match &**pattern {
                    Pattern::Read(_) => true,
                    Pattern::Operands { pattern, escape } => {
                        pattern.is_const() && escape.as_deref().is_none_or(Bound::is_const)
                    }
                }
        }
    }
}
