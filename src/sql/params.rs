//! The values a statement's parameters take (`docs/sql-expressions-plan.md`, section
//! 10): how a parameter is numbered, its value, and the values no parameter used.

use sqlparse::Span;
use sqlparse::ast::{
    Expr, ExprKind, FunctionArgs, InsertSource, Parameter, Query, SelectItem, Statement, TableRef,
};

use super::{Error, ParameterError};
use crate::model::tables::Value;

/// The values of a statement's parameters: positional ones in order, for `?` and
/// `?N`, and named ones by their whole name, prefix included (`:a`, `@a` and `$a` are
/// three parameters).
///
/// `?N` is parameter N, and a bare `?` takes the number after the largest so far in the
/// statement's text, the first being 1: so `?, ?5, ?` are 1, 5 and 6. A parameter is a
/// constant of its value's type when the plan is made, and `Value::Null` an untyped
/// NULL. A parameter with no value is [`ParameterError::NoValue`], and a value no
/// parameter uses [`ParameterError::Unused`], a gap in the numbers included.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Params {
    positional: Vec<Value>,
    named: Vec<(String, Value)>,
}

impl Params {
    /// No values.
    pub fn new() -> Self {
        Self::default()
    }

    /// The values of `?1`, `?2` and on, in order.
    pub fn positional(values: impl IntoIterator<Item = Value>) -> Self {
        Self {
            positional: values.into_iter().collect(),
            named: Vec::new(),
        }
    }

    /// The same values, and `value` for the parameter `name`, written with its prefix
    /// (`":a"`), in place of any value it had.
    pub fn named(mut self, name: impl Into<String>, value: Value) -> Self {
        let name = name.into();
        self.named.retain(|(n, _)| *n != name);
        self.named.push((name, value));
        self
    }

    /// How many values there are, positional and named.
    pub fn len(&self) -> usize {
        self.positional.len() + self.named.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// What a statement's planning has used of the values, nothing yet, and no bare `?`
    /// numbered before it is bound: each takes the number after the largest so far in
    /// the order bound.
    pub(super) fn uses(&self) -> Uses {
        Uses {
            largest: 0,
            numbers: Vec::new(),
            positional: vec![false; self.positional.len()],
            named: vec![false; self.named.len()],
            subqueries: 0,
        }
    }

    /// What `statement`'s planning has used of the values, nothing yet, with every bare
    /// `?` of it numbered by where it stands in the text (`docs/sql-subqueries-plan.md`,
    /// section 3): one pass over the statement, before anything is bound, so that a
    /// subquery in `FROM`, planned before the select items written before it, numbers
    /// as the text does.
    pub(super) fn uses_of(&self, statement: &Statement) -> Uses {
        let mut uses = self.uses();
        let mut found = parameters(statement);
        found.sort_unstable_by_key(|&(start, _)| start);
        let mut largest = 0u32;
        for (start, number) in found {
            match number {
                Some(n) => largest = largest.max(n),
                None => {
                    largest = largest.saturating_add(1);
                    uses.numbers.push((start, largest));
                }
            }
        }
        uses
    }

    /// The value of `parameter`, written at `span`: a bare `?` numbered as `uses` has
    /// it by its place in the text, or, for one the pass did not number, after the
    /// largest number taken so far; and marked used there.
    pub(super) fn value(
        &self,
        uses: &mut Uses,
        parameter: &Parameter,
        span: Span,
    ) -> Result<Value, Error> {
        let no_value = |name: String| Error::Parameter {
            kind: ParameterError::NoValue,
            name,
            span: Some(span),
        };
        match parameter {
            Parameter::Named { prefix, name } => {
                let name = format!("{prefix}{name}");
                match self.named.iter().position(|(n, _)| *n == name) {
                    Some(i) => {
                        uses.named[i] = true;
                        Ok(self.named[i].1.clone())
                    }
                    None => Err(no_value(name)),
                }
            }
            Parameter::Positional | Parameter::Numbered(_) => {
                let number = match parameter {
                    Parameter::Numbered(n) => *n,
                    _ => match uses.numbers.binary_search_by_key(&span.start, |&(s, _)| s) {
                        Ok(i) => uses.numbers[i].1,
                        Err(_) => uses.largest.saturating_add(1),
                    },
                };
                uses.largest = uses.largest.max(number);
                let i = number as usize - 1;
                match self.positional.get(i) {
                    Some(value) => {
                        uses.positional[i] = true;
                        Ok(value.clone())
                    }
                    None => Err(no_value(format!("?{number}"))),
                }
            }
        }
    }

    /// Refuses the first value no parameter used: by number, then named ones in the
    /// order given. Run after everything else is checked.
    pub(super) fn check_used(&self, uses: &Uses) -> Result<(), Error> {
        let unused = |name: String| Error::Parameter {
            kind: ParameterError::Unused,
            name,
            span: None,
        };
        if let Some(i) = uses.positional.iter().position(|used| !used) {
            return Err(unused(format!("?{}", i + 1)));
        }
        if let Some(i) = uses.named.iter().position(|used| !used) {
            return Err(unused(self.named[i].0.clone()));
        }
        Ok(())
    }
}

/// What a statement's planning keeps wherever in the statement it is: the values used,
/// the largest number a positional parameter has taken so far, the number of each bare
/// `?` by where it starts in the text, and how many subqueries have been planned, each
/// subquery's number among the statement's (`docs/sql-subqueries-plan.md`, section 15).
#[derive(Debug)]
pub(super) struct Uses {
    largest: u32,
    /// Each bare `?`'s number, by the byte it starts at, in the order of the text.
    numbers: Vec<(usize, u32)>,
    positional: Vec<bool>,
    named: Vec<bool>,
    subqueries: usize,
}

impl Uses {
    /// The number of the next subquery planned in the statement, from 0.
    pub(super) fn next_subquery(&mut self) -> usize {
        self.subqueries += 1;
        self.subqueries - 1
    }
}

/// A node the pass over a statement's parameters visits.
enum Visit<'a> {
    Expr(&'a Expr),
    Query(&'a Query),
}

/// Every positional parameter of `statement`, by the byte it starts at: `None` for a
/// bare `?`, the number for `?N`. A walk with a list of its own, which does not recurse.
fn parameters(statement: &Statement) -> Vec<(usize, Option<u32>)> {
    let mut stack: Vec<Visit<'_>> = Vec::new();
    match statement {
        Statement::Query(query) => stack.push(Visit::Query(query)),
        Statement::Insert(insert) => match &insert.source {
            InsertSource::Values(rows) => stack.extend(rows.iter().flatten().map(Visit::Expr)),
            InsertSource::Query(query) => stack.push(Visit::Query(query)),
        },
        Statement::Update(update) => {
            stack.extend(update.assignments.iter().map(|a| Visit::Expr(&a.value)));
            stack.extend(update.selection.iter().map(Visit::Expr));
            stack.extend(update.order_by.iter().map(|o| Visit::Expr(&o.expr)));
            if let Some(limit) = &update.limit {
                stack.push(Visit::Expr(&limit.count));
                stack.extend(limit.offset.iter().map(Visit::Expr));
            }
        }
        Statement::Delete(delete) => {
            stack.extend(delete.selection.iter().map(Visit::Expr));
            stack.extend(delete.order_by.iter().map(|o| Visit::Expr(&o.expr)));
            if let Some(limit) = &delete.limit {
                stack.push(Visit::Expr(&limit.count));
                stack.extend(limit.offset.iter().map(Visit::Expr));
            }
        }
        // A schema statement binds no parameter.
        _ => {}
    }
    let mut found = Vec::new();
    while let Some(visit) = stack.pop() {
        match visit {
            Visit::Query(query) => {
                for select in
                    std::iter::once(&query.select).chain(query.compounds.iter().map(|c| &c.select))
                {
                    for item in &select.projection {
                        if let SelectItem::Expr { expr, .. } = item {
                            stack.push(Visit::Expr(expr));
                        }
                    }
                    for item in &select.from {
                        let tables =
                            std::iter::once(&item.table).chain(item.joins.iter().map(|j| &j.table));
                        for table in tables {
                            if let TableRef::Subquery { subquery, .. } = table {
                                stack.push(Visit::Query(subquery));
                            }
                        }
                        stack.extend(
                            item.joins
                                .iter()
                                .filter_map(|j| j.on.as_ref())
                                .map(Visit::Expr),
                        );
                    }
                    stack.extend(select.selection.iter().map(Visit::Expr));
                    stack.extend(select.group_by.iter().map(Visit::Expr));
                    stack.extend(select.having.iter().map(Visit::Expr));
                }
                stack.extend(query.order_by.iter().map(|o| Visit::Expr(&o.expr)));
                if let Some(limit) = &query.limit {
                    stack.push(Visit::Expr(&limit.count));
                    stack.extend(limit.offset.iter().map(Visit::Expr));
                }
            }
            Visit::Expr(expr) => match &expr.kind {
                ExprKind::Parameter(Parameter::Positional) => found.push((expr.span.start, None)),
                ExprKind::Parameter(Parameter::Numbered(n)) => {
                    found.push((expr.span.start, Some(*n)))
                }
                ExprKind::Unary { operand, .. } => stack.push(Visit::Expr(operand)),
                ExprKind::Binary { left, right, .. } => {
                    stack.push(Visit::Expr(left));
                    stack.push(Visit::Expr(right));
                }
                ExprKind::Logical { operands, .. } | ExprKind::Row(operands) => {
                    stack.extend(operands.iter().map(Visit::Expr))
                }
                ExprKind::Function {
                    args: FunctionArgs::List(args),
                    ..
                } => stack.extend(args.iter().map(Visit::Expr)),
                ExprKind::Cast { expr, .. }
                | ExprKind::Collate { expr, .. }
                | ExprKind::IsNull { expr, .. }
                | ExprKind::IsBoolean { expr, .. } => stack.push(Visit::Expr(expr)),
                ExprKind::Subquery(query) | ExprKind::Exists(query) => {
                    stack.push(Visit::Query(query))
                }
                ExprKind::InList { expr, list, .. } => {
                    stack.push(Visit::Expr(expr));
                    stack.extend(list.iter().map(Visit::Expr));
                }
                ExprKind::InSubquery { expr, subquery, .. }
                | ExprKind::Quantified {
                    left: expr,
                    subquery,
                    ..
                } => {
                    stack.push(Visit::Expr(expr));
                    stack.push(Visit::Query(subquery));
                }
                ExprKind::Like {
                    expr,
                    pattern,
                    escape,
                    ..
                } => {
                    stack.push(Visit::Expr(expr));
                    stack.push(Visit::Expr(pattern));
                    stack.extend(escape.iter().map(|e| Visit::Expr(e)));
                }
                ExprKind::Regexp { expr, pattern, .. } => {
                    stack.push(Visit::Expr(expr));
                    stack.push(Visit::Expr(pattern));
                }
                ExprKind::Between {
                    expr, low, high, ..
                } => {
                    stack.push(Visit::Expr(expr));
                    stack.push(Visit::Expr(low));
                    stack.push(Visit::Expr(high));
                }
                ExprKind::Null
                | ExprKind::Boolean(_)
                | ExprKind::Integer(_)
                | ExprKind::Decimal(_)
                | ExprKind::String(_)
                | ExprKind::Blob(_)
                | ExprKind::Parameter(Parameter::Named { .. })
                | ExprKind::Column { .. }
                | ExprKind::Function {
                    args: FunctionArgs::Wildcard,
                    ..
                } => {}
            },
        }
    }
    found
}
