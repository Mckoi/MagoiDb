//! Running a subquery (`docs/sql-subqueries-plan.md`, sections 4 and 7): the one place
//! the executor knows one. The evaluator meets a subquery and calls the [`Runner`]
//! through the trait object of its environment; a run is the subquery's node executed
//! as a statement's query is, on the same transaction, with the same factor and its own
//! budget of held tables, and its own captured values.
//!
//! - **Lazily**: a subquery is run when the evaluation of an expression reaches it, and
//!   not before; one that no row reaches is not run.
//! - **How often**: an uncorrelated one at most once a statement, its result kept by
//!   its number, wherever it stands, inside a correlated one too; a correlated one each
//!   time it is evaluated, nothing kept. What is kept is in memory, outside the budget
//!   of held tables. A run that fails keeps nothing, and fails the statement.
//! - **What a form asks for**: a scalar two rows at most, the second its error;
//!   `EXISTS` one row; a correlated `IN` rows until one equals the operand; an
//!   uncorrelated `IN` every row, kept as a set. A quantified comparison
//!   (`docs/sql-quantified-plan.md`, section 6), correlated, rows until one decides it,
//!   or one row for a NULL operand; uncorrelated, every row, kept as its edges: the
//!   least value, the greatest, whether a NULL was among them and whether there was a
//!   row.
//! - **No borrow of what is kept is held across a run**, since runs nest, 16 deep at
//!   most: the evaluator calls the executor, which calls the evaluator.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::ops::ControlFlow;
use std::rc::Rc;

use sqlparse::Span;

use super::{Limits, note, query_each};
use crate::magoi::Connector;
use crate::model::tables::{Tx, Value};
use crate::sql::Error;
use crate::sql::expr::eval::{Edges, Env, How, Set, Subqueries, eval, order};
use crate::sql::expr::{By, Capture, Fails, Subquery};
use crate::sql::plan::Derived;

/// What an uncorrelated subquery gave, kept for the statement.
#[derive(Clone)]
enum Kept {
    Scalar(Value),
    Exists(bool),
    Set(Rc<Set>),
    /// A quantified comparison's edges (`docs/sql-quantified-plan.md`, section 6).
    Edges(Rc<Edges>),
    /// A subquery in `FROM`'s rows.
    Rows(Rc<Vec<Vec<Value>>>),
}

/// What runs a statement's subqueries: the transaction, the limits of a run, and what
/// each uncorrelated subquery gave, by its number.
pub(super) struct Runner<'t, C: Connector> {
    tx: &'t Tx<C>,
    limits: Limits,
    kept: RefCell<HashMap<usize, Kept>>,
}

impl<'t, C: Connector> Runner<'t, C> {
    pub(super) fn new(tx: &'t Tx<C>, limits: Limits) -> Self {
        Self {
            tx,
            limits,
            kept: RefCell::new(HashMap::new()),
        }
    }

    /// The environment of the statement's own expressions: no captured values.
    pub(super) fn env(&self) -> Env<'_> {
        Env {
            collations: self.tx.db().collations(),
            outer: &[],
            subqueries: self,
        }
    }

    /// What the uncorrelated subquery `id` gave, if it has run.
    fn kept(&self, id: usize) -> Option<Kept> {
        self.kept.borrow().get(&id).cloned()
    }

    fn keep(&self, id: usize, kept: Kept) {
        self.kept.borrow_mut().insert(id, kept);
    }

    /// The values `subquery` captures, for `row`, the row in hand, in `env`: a column's
    /// copied, a value of the query around it copied, an alias's value evaluated, each
    /// once, before the run reads anything.
    fn captured(&self, subquery: &Subquery, row: &[Value], env: &Env<'_>) -> Fails<Vec<Value>> {
        subquery
            .captures
            .iter()
            .map(|capture| match capture {
                Capture::Column(p) => Ok(row[*p].clone()),
                Capture::Outer(j) => Ok(env.outer[*j].clone()),
                Capture::Alias(value) => Ok(eval(value, row, env)?.into_owned()),
            })
            .collect()
    }

    /// One run of `subquery` for `row`, its result rows given to `each`, which can stop
    /// them.
    fn run(
        &self,
        subquery: &Subquery,
        row: &[Value],
        env: &Env<'_>,
        each: impl FnMut(Vec<Value>) -> Result<ControlFlow<()>, Error>,
    ) -> Fails<()> {
        let outer = self.captured(subquery, row, env)?;
        note::run();
        let env = Env {
            collations: env.collations,
            outer: &outer,
            subqueries: self,
        };
        query_each(self.tx, &subquery.node, &env, self.limits, each).map_err(Box::new)
    }
}

impl<C: Connector> Subqueries for Runner<'_, C> {
    fn derived(&self, derived: &Derived) -> Result<Rc<Vec<Vec<Value>>>, Error> {
        if let Some(Kept::Rows(rows)) = self.kept(derived.id) {
            return Ok(rows);
        }
        note::run();
        // It sees nothing outside itself: no captured values.
        let env = Env {
            collations: self.tx.db().collations(),
            outer: &[],
            subqueries: self,
        };
        let mut rows = Vec::new();
        query_each(self.tx, &derived.node, &env, self.limits, |row| {
            rows.push(row);
            Ok(ControlFlow::Continue(()))
        })?;
        let rows = Rc::new(rows);
        self.keep(derived.id, Kept::Rows(rows.clone()));
        Ok(rows)
    }

    fn set(&self, subquery: &Subquery, by: &By, row: &[Value], env: &Env<'_>) -> Fails<Rc<Set>> {
        if let Some(Kept::Set(set)) = self.kept(subquery.id) {
            return Ok(set);
        }
        let mut values = Vec::new();
        self.run(subquery, row, env, |mut result| {
            values.push(result.pop().expect("an IN's subquery has one column"));
            Ok(ControlFlow::Continue(()))
        })?;
        let set = Rc::new(Set::of(values, by, env.collations));
        self.keep(subquery.id, Kept::Set(set.clone()));
        Ok(set)
    }

    fn edges(
        &self,
        subquery: &Subquery,
        by: &By,
        row: &[Value],
        env: &Env<'_>,
    ) -> Fails<Rc<Edges>> {
        if let Some(Kept::Edges(edges)) = self.kept(subquery.id) {
            return Ok(edges);
        }
        let mut edges = Edges::default();
        self.run(subquery, row, env, |mut result| {
            let value = result
                .pop()
                .expect("a quantified comparison's subquery has one column");
            edges.take(value, by, env.collations);
            Ok(ControlFlow::Continue(()))
        })?;
        let edges = Rc::new(edges);
        self.keep(subquery.id, Kept::Edges(edges.clone()));
        Ok(edges)
    }

    fn quantified(
        &self,
        subquery: &Subquery,
        x: &Value,
        how: &How<'_>,
        span: Span,
        row: &[Value],
        env: &Env<'_>,
    ) -> Fails<Option<bool>> {
        if !subquery.is_correlated() {
            let edges = self.edges(subquery, how.by, row, env)?;
            return edges.answer(x, how, span, env.collations);
        }
        // Correlated: until a value decides it, or for a NULL `x` the first row.
        let (mut any, mut null, mut decided) = (false, false, false);
        self.run(subquery, row, env, |mut result| {
            any = true;
            let value = result
                .pop()
                .expect("a quantified comparison's subquery has one column");
            if x.is_null() {
                return Ok(ControlFlow::Break(()));
            }
            match how
                .decides(x, &value, span, env.collations)
                .map_err(|e| *e)?
            {
                Some(true) => {
                    decided = true;
                    Ok(ControlFlow::Break(()))
                }
                Some(false) => Ok(ControlFlow::Continue(())),
                None => {
                    null = true;
                    Ok(ControlFlow::Continue(()))
                }
            }
        })?;
        Ok(match (any, decided) {
            (false, _) => Some(how.all),
            (true, true) => Some(!how.all),
            (true, false) => how.undecided(x.is_null() || null),
        })
    }

    fn scalar(&self, subquery: &Subquery, row: &[Value], env: &Env<'_>) -> Fails<Value> {
        let keep = !subquery.is_correlated();
        if keep && let Some(Kept::Scalar(value)) = self.kept(subquery.id) {
            return Ok(value);
        }
        let mut first = None;
        let mut rows = 0;
        self.run(subquery, row, env, |mut result| {
            rows += 1;
            if rows > 1 {
                return Ok(ControlFlow::Break(()));
            }
            first = result.pop();
            Ok(ControlFlow::Continue(()))
        })?;
        if rows > 1 {
            return Err(Box::new(Error::Evaluation {
                what: "a subquery of more than one row where a value stands",
                span: subquery.span,
            }));
        }
        let value = first.unwrap_or(Value::Null);
        if keep {
            self.keep(subquery.id, Kept::Scalar(value.clone()));
        }
        Ok(value)
    }

    fn exists(&self, subquery: &Subquery, row: &[Value], env: &Env<'_>) -> Fails<bool> {
        let keep = !subquery.is_correlated();
        if keep && let Some(Kept::Exists(found)) = self.kept(subquery.id) {
            return Ok(found);
        }
        let mut found = false;
        self.run(subquery, row, env, |_| {
            found = true;
            Ok(ControlFlow::Break(()))
        })?;
        if keep {
            self.keep(subquery.id, Kept::Exists(found));
        }
        Ok(found)
    }

    fn contains(
        &self,
        subquery: &Subquery,
        x: &Value,
        by: &By,
        span: Span,
        row: &[Value],
        env: &Env<'_>,
    ) -> Fails<Option<bool>> {
        if !subquery.is_correlated() {
            let set = self.set(subquery, by, row, env)?;
            return set.contains(x, by, span, env.collations);
        }
        // Correlated: until a value equals `x`, or for a NULL `x` the first row.
        let (mut any, mut null, mut found) = (false, false, false);
        self.run(subquery, row, env, |mut result| {
            any = true;
            let value = result.pop().expect("an IN's subquery has one column");
            if x.is_null() {
                return Ok(ControlFlow::Break(()));
            }
            match order(by, x, &value, span, env.collations).map_err(|e| *e)? {
                Some(Ordering::Equal) => {
                    found = true;
                    Ok(ControlFlow::Break(()))
                }
                Some(_) => Ok(ControlFlow::Continue(())),
                None => {
                    null = true;
                    Ok(ControlFlow::Continue(()))
                }
            }
        })?;
        Ok(match (any, found) {
            (false, _) => Some(false),
            (true, true) => Some(true),
            (true, false) if x.is_null() || null => None,
            (true, false) => Some(false),
        })
    }
}
