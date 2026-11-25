//! Binding (`docs/sql-expressions-plan.md`, sections 3, 4, 6 and 9): the walk that
//! refuses the forms the layer does not run, and the binder, which resolves names and
//! parameters, gives each expression its type and checks it, settles how each
//! comparison compares, and folds constants.
//!
//! **The order of refusals.** The walk for unsupported forms reads nothing and runs
//! first, over every expression of the query. The binder then binds the operands of
//! each form from left to right and checks each type as soon as it is known: an
//! operand that is wrong alone is refused before the next is bound, and two that
//! disagree once both are. So the first problem in the order written is the one
//! refused.
//!
//! **The stack.** The binder recurses once for each level of the expression, so its
//! frames are kept small (the plan's section 12, measured in its step 7): [`Binder::bind`]
//! picks the function of a form and makes one call, so that its frame holds one
//! result and not one for each form; the walk returns its error boxed ([`Fails`]),
//! since `Error` is 112 bytes; and [`Typed`] is three words, its collation boxed.

use sqlparse::Span;
use sqlparse::ast::{BinaryOp, DataType, Expr, ExprKind, FunctionArgs, UnaryOp};

use super::eval::eval;
use super::func::{FUNCTIONS, Named, Takes};
use super::like::Pattern;
use super::{ArithmeticOp, Bound, By, CompareOp, Fails, cast};
use crate::model::tables::{Collations, Column, DEFAULT_COLLATION, Type, Value};
use crate::sql::names;
use crate::sql::params::Uses;
use crate::sql::{Error, NameError, Params};

/// Refuses the first form of expression in `expr` the layer does not run, in the
/// order written: an aggregate function, `REGEXP`, a scalar subquery, `EXISTS`, `IN
/// (subquery)`. It goes into a call's arguments and a `LIKE`'s operands, so that a form
/// inside one is refused first, as inside any other form. It reads nothing, and walks with a
/// list of its own, not by recursion.
pub(in crate::sql) fn check_supported(expr: &Expr) -> Result<(), Error> {
    let mut stack = vec![expr];
    while let Some(expr) = stack.pop() {
        if let Some(what) = unsupported(&expr.kind) {
            return Err(Error::Unsupported {
                what,
                span: Some(expr.span),
            });
        }
        // The operands, pushed so that the first written is taken first.
        let at = stack.len();
        match &expr.kind {
            ExprKind::Unary { operand, .. } => stack.push(operand),
            ExprKind::Binary { left, right, .. } => stack.extend([&**left, &**right]),
            ExprKind::Logical { operands, .. } => stack.extend(operands),
            ExprKind::Cast { expr, .. }
            | ExprKind::Collate { expr, .. }
            | ExprKind::IsNull { expr, .. }
            | ExprKind::IsBoolean { expr, .. } => stack.push(expr),
            ExprKind::InList { expr, list, .. } => {
                stack.push(expr);
                stack.extend(list);
            }
            ExprKind::Between {
                expr, low, high, ..
            } => stack.extend([&**expr, &**low, &**high]),
            ExprKind::Function {
                args: FunctionArgs::List(args),
                ..
            } => stack.extend(args),
            ExprKind::Like {
                expr,
                pattern,
                escape,
                ..
            } => {
                stack.extend([&**expr, &**pattern]);
                stack.extend(escape.as_deref());
            }
            _ => {}
        }
        stack[at..].reverse();
    }
    Ok(())
}

/// What is refused of a form of expression, or `None` for one the layer runs. A call
/// is refused if its name is an aggregate's, found by the rule of names; a scalar
/// function's, or a name the table lacks, passes, for the binder.
fn unsupported(kind: &ExprKind) -> Option<&'static str> {
    Some(match kind {
        ExprKind::Function { name, .. } if is_aggregate(name) => "an aggregate function",
        ExprKind::Regexp { .. } => "REGEXP",
        ExprKind::Subquery(_) => "a subquery",
        ExprKind::Exists(_) => "EXISTS",
        ExprKind::InSubquery { .. } => "IN (subquery)",
        _ => return None,
    })
}

/// Whether `name` is an aggregate's in the table of functions, by the rule of names.
fn is_aggregate(name: &sqlparse::ast::Ident) -> bool {
    let aggregates = FUNCTIONS
        .iter()
        .filter(|(_, named)| *named == Named::Aggregate)
        .map(|(name, _)| *name);
    // No two names of the table differ only in case, so none is ambiguous.
    matches!(names::find(name, aggregates), Ok(Some(_)))
}

/// A bound expression, its type (`None` for an untyped NULL) and where its collation
/// came from (`None` for no collation: a string, a parameter, a cast, an operand that
/// is not TEXT).
#[derive(Debug)]
pub(in crate::sql) struct Typed {
    pub(in crate::sql) bound: Box<Bound>,
    pub(in crate::sql) ty: Option<Type>,
    collation: Option<Box<Origin>>,
}

/// Where a TEXT operand's collation comes from, for the comparison above it.
#[derive(Debug)]
enum Origin {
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

/// What expressions are bound against: the source's columns, the name its table goes
/// by, the collations of the handle, and the values of the parameters.
pub(in crate::sql) struct Binder<'a> {
    collations: &'a Collations,
    columns: &'a [Column],
    goes_by: &'a str,
    params: &'a Params,
    uses: &'a mut Uses,
}

impl<'a> Binder<'a> {
    pub(in crate::sql) fn new(
        collations: &'a Collations,
        columns: &'a [Column],
        goes_by: &'a str,
        params: &'a Params,
        uses: &'a mut Uses,
    ) -> Self {
        Self {
            collations,
            columns,
            goes_by,
            params,
            uses,
        }
    }

    /// The binder for what names no column, a `LIMIT` and its `OFFSET`: the same name
    /// to go by, collations and parameters, and no columns.
    pub(in crate::sql) fn without_columns(self) -> Self {
        Self {
            columns: &[],
            ..self
        }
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
            _ => Self::refused,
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
        let value = self.params.value(self.uses, parameter, expr.span)?;
        let ty = value.type_of();
        Ok(Typed::new(Bound::Const(value), ty))
    }

    fn column(&mut self, expr: &Expr) -> Bind {
        let ExprKind::Column { table, name } = &expr.kind else {
            unreachable!("column() is given a column");
        };
        if let Some(table) = table {
            names::qualifier(table, self.goes_by)?;
        }
        let i = names::column(self.columns, name)?;
        let column = &self.columns[i];
        let mut typed = Typed::new(Bound::Column(i), Some(column.ty()));
        if column.ty() == Type::Text {
            let collation = column.collation().unwrap_or(DEFAULT_COLLATION);
            typed.collation = Some(Box::new(Origin::Column(collation.to_string())));
        }
        Ok(typed)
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
        let (op, what) = match op {
            BinaryOp::Eq => (CompareOp::Eq, "`=` takes two values of one type"),
            BinaryOp::NotEq => (CompareOp::NotEq, "`<>` takes two values of one type"),
            BinaryOp::Lt => (CompareOp::Lt, "`<` takes two values of one type"),
            BinaryOp::LtEq => (CompareOp::LtEq, "`<=` takes two values of one type"),
            BinaryOp::Gt => (CompareOp::Gt, "`>` takes two values of one type"),
            _ => (CompareOp::GtEq, "`>=` takes two values of one type"),
        };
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
    /// soon as it is known. Its result has no collation.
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
            Named::Aggregate => return self.refused(expr),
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
            match eval(&bound, &[], self.collations) {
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

/// Whether every operand of `bound` is a constant, so that it can be folded.
fn foldable(bound: &Bound) -> bool {
    match bound {
        Bound::Const(_) | Bound::Column(_) => false,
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
