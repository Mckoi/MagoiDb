//! Evaluation (`docs/sql-expressions-plan.md`, sections 5 to 7 and 9, and
//! `docs/sql-functions-plan.md`, sections 6 and 8): a bound expression's value for a
//! row, with three-valued logic, comparison in the index's order (an INTEGER against a
//! REAL exactly), arithmetic, calls and `LIKE`.
//!
//! **The order.** Operands are evaluated from left to right. `AND` and `OR` stop at
//! the first operand that decides them; `BETWEEN` is `x >= low AND x <= high`, and
//! does not evaluate `high` when `x >= low` is FALSE; `IN` evaluates nothing with an
//! empty list, no element when the operand is NULL, and no element after the first
//! equal one; `coalesce` no argument after the first that is not NULL; a quantified
//! comparison evaluates its operand and then runs its subquery, a NULL operand's too, a
//! correlated one only until a value decides it. Every other form
//! evaluates all its operands, a call all its arguments and a `LIKE` its value, pattern
//! and escape. An error is raised only by
//! an operand that is evaluated.
//!
//! **The stack.** [`eval`] recurses once for each level of the expression: it picks
//! the function of a form and makes one call, and its error is boxed ([`Fails`]), so
//! that its frame stays small. A column's value is borrowed from the row, and a
//! constant's from the plan.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::rc::Rc;

use sqlparse::Span;
use sqlparse::ast::LogicalOp;

use super::func::{self, Function};
use super::like::{self, Pattern};
use super::list::searched_from;
use super::text;
use super::{ArithmeticOp, Bound, By, CompareOp, Fails, RowForm, Subquery, cast};
use crate::model::tables::{Collations, Value};
use crate::sql::Error;
use crate::sql::exec::{Each, memory::Memory};
use crate::sql::plan::Derived;

type Evaluated<'a> = Fails<Cow<'a, Value>>;

/// The function that evaluates a form.
type Form = for<'a> fn(&'a Bound, &'a [Value], &Env<'a>) -> Evaluated<'a>;

/// The function that evaluates a form over rows.
type OfRows = for<'a> fn(&'a RowForm, &'a [Value], &Env<'a>) -> Evaluated<'a>;

/// What an expression is evaluated in (`docs/sql-subqueries-plan.md`, section 7): the
/// handle's collations, the values captured by the query being run, and what runs a
/// subquery. The evaluator stays apart from the transaction: what runs a subquery is a
/// trait object the executor gives.
#[derive(Clone, Copy)]
pub(in crate::sql) struct Env<'a> {
    pub(in crate::sql) collations: &'a Collations,
    /// The captured values of the query being run: none for the statement's.
    pub(in crate::sql) outer: &'a [Value],
    /// Runs a subquery, and keeps what an uncorrelated one gave.
    pub(in crate::sql) subqueries: &'a dyn Subqueries,
}

impl<'a> Env<'a> {
    /// The environment of what is evaluated when the plan is made, a fold or a
    /// `LIMIT`: no captured values, and nothing that runs a subquery, since nothing
    /// evaluated then holds one.
    pub(in crate::sql) fn plain(collations: &'a Collations) -> Self {
        Self {
            collations,
            outer: &[],
            subqueries: &NoSubqueries,
        }
    }
}

/// What runs the subqueries of the expressions evaluated: the executor's, which holds
/// the transaction and the results kept for the statement.
pub(in crate::sql) trait Subqueries {
    /// Whether what is evaluated is to end (`docs/sql-stop-plan.md`, section 4): the
    /// statement's flag is set. While a plan is made there is no statement to stop, and the
    /// answer is yes, so that a long evaluation of constants is left for a row to reach.
    fn stopped(&self) -> bool;

    /// What the bytes of the rows held are counted in (section 6), where they have a limit.
    fn memory(&self) -> Option<&Memory<'_>>;

    /// A scalar subquery's value for `row`, the row in hand: its one column's value for
    /// its one row, NULL for none, an error for more than one.
    fn scalar(&self, subquery: &Subquery, row: &[Value], env: &Env<'_>) -> Fails<Value>;

    /// Whether the subquery gives a row, for `row`.
    fn exists(&self, subquery: &Subquery, row: &[Value], env: &Env<'_>) -> Fails<bool>;

    /// `x IN (subquery)` for `row`, `x` evaluated: TRUE if a value of the subquery equals
    /// it by `by`, else NULL if `x` or a value is NULL, else FALSE; FALSE for no rows.
    fn contains(
        &self,
        subquery: &Subquery,
        x: &Value,
        by: &By,
        span: Span,
        row: &[Value],
        env: &Env<'_>,
    ) -> Fails<Option<bool>>;

    /// The set of an uncorrelated `IN`'s subquery, its values compared by `by`: for a
    /// range made from it (`docs/sql-subqueries-plan.md`, section 8), and for the `IN`.
    fn set(&self, subquery: &Subquery, by: &By, row: &[Value], env: &Env<'_>) -> Fails<Rc<Set>>;

    /// The edges of an uncorrelated quantified comparison's subquery, by `by`
    /// (`docs/sql-quantified-plan.md`, section 6): run when first asked for, and kept;
    /// for a range made from them (section 7), and for the comparison.
    fn edges(&self, subquery: &Subquery, by: &By, row: &[Value], env: &Env<'_>)
    -> Fails<Rc<Edges>>;

    /// `x op ANY (subquery)` or `x op ALL (subquery)` for `row`, `x` evaluated: `how` is
    /// the operator, the quantifier and `by` together. From the edges where the subquery
    /// is uncorrelated; by a run that stops when the answer is decided where it is not.
    fn quantified(
        &self,
        subquery: &Subquery,
        x: &Value,
        how: &How<'_>,
        span: Span,
        row: &[Value],
        env: &Env<'_>,
    ) -> Fails<Option<bool>>;

    /// The rows of a subquery in `FROM` (`docs/sql-subqueries-plan.md`, section 10), in
    /// its query's order: run when it is first read, and kept for the statement.
    fn derived(&self, derived: &Derived) -> Result<Rc<Vec<Vec<Value>>>, Error>;

    /// The rows of a subquery in `FROM` that a block reads first, in its query's order, each
    /// given to `each`, which can stop them (`docs/sql-from-rows-plan.md`, section 3): those
    /// kept, if it has run; else as they are made, nothing kept, where that block runs once a
    /// statement and few enough are open; else run and kept, as [`Subqueries::derived`] does.
    fn derived_each(&self, derived: &Derived, each: &mut Each<'_>) -> Result<(), Error>;

    /// A row subquery's one row for `row` (`docs/sql-row-values-plan.md`, section 6): its
    /// columns' values, NULLs for no row, an error for a second. Run when an element is
    /// first reached, and kept: an uncorrelated one's for the statement, a correlated
    /// one's with the captured values it was run for, the last.
    fn row(&self, subquery: &Subquery, row: &[Value], env: &Env<'_>) -> Fails<Rc<Vec<Value>>>;

    /// The rows of an uncorrelated subquery of several columns, by `by`, each pair's: run
    /// when first asked for, and kept; for an `IN` and a quantified comparison of a row,
    /// and for a read made from them.
    fn row_set(
        &self,
        subquery: &Subquery,
        by: &[By],
        row: &[Value],
        env: &Env<'_>,
    ) -> Fails<Rc<RowSet>>;

    /// `x IN (subquery)` of a row `x`, evaluated, for `row`: TRUE if a row of the subquery
    /// equals it, every pair TRUE by its `by`; else NULL if one row's comparison is NULL;
    /// else FALSE, and FALSE for no rows.
    fn contains_row(
        &self,
        subquery: &Subquery,
        x: &[Value],
        by: &[By],
        span: Span,
        row: &[Value],
        env: &Env<'_>,
    ) -> Fails<Option<bool>>;

    /// `x op ANY (subquery)` or `ALL` of a row `x`, evaluated, for `row`, by `how`.
    fn quantified_row(
        &self,
        subquery: &Subquery,
        x: &[Value],
        how: &RowHow<'_>,
        span: Span,
        row: &[Value],
        env: &Env<'_>,
    ) -> Fails<Option<bool>>;
}

/// Two rows compared by `op` (`docs/sql-row-values-plan.md`, section 4), their values in
/// hand: `=` the `AND` of the pairs and `<>` their `OR`; the other four by the first pair
/// that is not equal, NULL if it holds a NULL.
pub(in crate::sql) fn compare_rows(
    op: CompareOp,
    x: &[Value],
    r: &[Value],
    by: &[By],
    span: Span,
    collations: &Collations,
) -> Fails<Option<bool>> {
    let mut null = false;
    for ((a, b), by) in x.iter().zip(r).zip(by) {
        let o = order(by, a, b, span, collations)?;
        match (op, o) {
            (CompareOp::Eq, Some(Ordering::Equal)) | (CompareOp::NotEq, Some(Ordering::Equal)) => {}
            (CompareOp::Eq, Some(_)) => return Ok(Some(false)),
            (CompareOp::NotEq, Some(_)) => return Ok(Some(true)),
            (CompareOp::Eq | CompareOp::NotEq, None) => null = true,
            (_, None) => return Ok(None),
            (_, Some(Ordering::Equal)) => {}
            (_, Some(o)) => return Ok(Some(holds(op, o))),
        }
    }
    Ok(match op {
        CompareOp::Eq | CompareOp::NotEq if null => None,
        _ => Some(holds(op, Ordering::Equal)),
    })
}

/// How a quantified comparison of rows compares (`docs/sql-row-values-plan.md`, section
/// 6): its operator, its quantifier and each pair's `By`, which travel as one value.
pub(in crate::sql) struct RowHow<'a> {
    pub(in crate::sql) op: CompareOp,
    /// `ALL`, else `ANY`.
    pub(in crate::sql) all: bool,
    pub(in crate::sql) by: &'a [By],
}

impl RowHow<'_> {
    /// Whether `x op r`, the comparison of two rows, decides it: TRUE decides an `ANY`,
    /// FALSE an `ALL`. `None` where the comparison is NULL.
    pub(in crate::sql) fn decides(
        &self,
        x: &[Value],
        r: &[Value],
        span: Span,
        collations: &Collations,
    ) -> Fails<Option<bool>> {
        let c = compare_rows(self.op, x, r, self.by, span, collations)?;
        Ok(c.map(|c| c != self.all))
    }

    /// The answer where no row decided it: NULL if one comparison was NULL, else FALSE for
    /// `ANY` and TRUE for `ALL`, which is also the answer over no rows.
    pub(in crate::sql) fn undecided(&self, null: bool) -> Option<bool> {
        (!null).then_some(self.all)
    }
}

/// The rows an uncorrelated subquery of several columns gave, for `IN` and for a
/// quantified comparison of a row (`docs/sql-row-values-plan.md`, section 6).
pub(in crate::sql) struct RowSet {
    /// The rows with no NULL, each once, sorted element by element: each element in its
    /// own type's order, TEXT by its pair's collation.
    complete: Vec<Vec<Value>>,
    /// The rows that hold a NULL, each once.
    partial: Vec<Vec<Value>>,
}

impl RowSet {
    /// The set of `rows`, each compared with an operand by `by`, each pair's.
    pub(in crate::sql) fn of(rows: Vec<Vec<Value>>, by: &[By], collations: &Collations) -> RowSet {
        // NULL first, then each element in its own type's order, TEXT by its pair's
        // collation: a total order, so that equal rows sort side by side.
        let cmp = |a: &Vec<Value>, b: &Vec<Value>| {
            for ((x, y), by) in a.iter().zip(b).zip(by) {
                let o = match (x.is_null(), y.is_null()) {
                    (true, true) => Ordering::Equal,
                    (true, false) => Ordering::Less,
                    (false, true) => Ordering::Greater,
                    (false, false) => {
                        let collation = match by {
                            By::Index(collation) => collation.as_deref(),
                            By::Numbers => None,
                        };
                        collations
                            .compare(collation, x, y)
                            .expect("a column's values, of one type, in a collation the handle has")
                    }
                };
                if o != Ordering::Equal {
                    return o;
                }
            }
            Ordering::Equal
        };
        let (mut partial, mut complete): (Vec<_>, Vec<_>) =
            (rows.into_iter()).partition(|r: &Vec<Value>| r.iter().any(Value::is_null));
        for rows in [&mut complete, &mut partial] {
            rows.sort_by(cmp);
            rows.dedup_by(|a, b| cmp(a, b) == Ordering::Equal);
        }
        RowSet { complete, partial }
    }

    /// Whether the subquery gave no row.
    pub(in crate::sql) fn is_empty(&self) -> bool {
        self.complete.is_empty() && self.partial.is_empty()
    }

    /// Every row it holds.
    pub(in crate::sql) fn rows(&self) -> impl Iterator<Item = &Vec<Value>> {
        self.complete.iter().chain(&self.partial)
    }

    /// The rows with no NULL, sorted, each once: a read made from the set reads them as
    /// points (`docs/sql-row-values-plan.md`, section 7).
    pub(in crate::sql) fn complete(&self) -> &[Vec<Value>] {
        &self.complete
    }

    /// `x IN (the rows)`, by `by` (section 6's table): FALSE over no rows; a complete `x`
    /// searched for among the complete rows, TRUE if found; else NULL if a row equals it
    /// wherever neither is NULL, the partial rows for a complete `x` and every row for a
    /// partial one; else FALSE.
    pub(in crate::sql) fn contains(
        &self,
        x: &[Value],
        by: &[By],
        span: Span,
        collations: &Collations,
    ) -> Fails<Option<bool>> {
        if self.is_empty() {
            return Ok(Some(false));
        }
        let complete = !x.iter().any(Value::is_null);
        if complete {
            let (mut low, mut high) = (0, self.complete.len());
            while low < high {
                let mid = (low + high) / 2;
                match row_order(&self.complete[mid], x, by, span, collations)? {
                    Ordering::Less => low = mid + 1,
                    Ordering::Greater => high = mid,
                    Ordering::Equal => return Ok(Some(true)),
                }
            }
        }
        let others = if complete {
            &self.complete[..0]
        } else {
            &self.complete[..]
        };
        for r in others.iter().chain(&self.partial) {
            if compare_rows(CompareOp::Eq, x, r, by, span, collations)? != Some(false) {
                return Ok(None);
            }
        }
        Ok(Some(false))
    }

    /// `x op ANY` or `x op ALL` of the rows, by `how` (section 6): over no rows FALSE for
    /// `ANY` and TRUE for `ALL`; a complete `x` against the first and the last complete
    /// rows, by the quantified plan's "From the edges", then each partial row until one
    /// decides; a partial `x` against every row until one decides; then NULL if a
    /// comparison was NULL, else FALSE for `ANY` and TRUE for `ALL`.
    pub(in crate::sql) fn answer(
        &self,
        x: &[Value],
        how: &RowHow<'_>,
        span: Span,
        collations: &Collations,
    ) -> Fails<Option<bool>> {
        if self.is_empty() {
            return Ok(Some(how.all));
        }
        let complete = !x.iter().any(Value::is_null);
        if complete
            && let (Some(least), Some(greatest)) = (self.complete.first(), self.complete.last())
        {
            let holds = |r: &[Value]| -> Fails<bool> {
                let c = compare_rows(how.op, x, r, how.by, span, collations)?;
                Ok(c.expect("two rows with no NULL"))
            };
            let decided = match (how.op, how.all) {
                (CompareOp::Lt | CompareOp::LtEq, false) => holds(greatest)?,
                (CompareOp::Gt | CompareOp::GtEq, false) => holds(least)?,
                (CompareOp::Lt | CompareOp::LtEq, true) => !holds(least)?,
                (CompareOp::Gt | CompareOp::GtEq, true) => !holds(greatest)?,
                (CompareOp::NotEq, false) => holds(least)? || holds(greatest)?,
                (CompareOp::Eq, true) => !holds(least)? || !holds(greatest)?,
                (CompareOp::Eq, false) | (CompareOp::NotEq, true) => {
                    unreachable!("`= ANY` and `<> ALL` are bound to `IN`")
                }
            };
            if decided {
                return Ok(Some(!how.all));
            }
        }
        let others = if complete {
            &self.complete[..0]
        } else {
            &self.complete[..]
        };
        let mut null = false;
        for r in others.iter().chain(&self.partial) {
            match how.decides(x, r, span, collations)? {
                Some(true) => return Ok(Some(!how.all)),
                Some(false) => {}
                None => null = true,
            }
        }
        Ok(how.undecided(null))
    }
}

/// How the complete row `r` and the complete row `x` compare, element by element by
/// `by`: the order the complete rows of a [`RowSet`] are sorted in.
fn row_order(
    r: &[Value],
    x: &[Value],
    by: &[By],
    span: Span,
    collations: &Collations,
) -> Fails<Ordering> {
    for ((a, b), by) in r.iter().zip(x).zip(by) {
        match order(by, a, b, span, collations)?.expect("neither is NULL") {
            Ordering::Equal => {}
            o => return Ok(o),
        }
    }
    Ok(Ordering::Equal)
}

/// The values an uncorrelated `IN`'s subquery gave: each once, in the order of the
/// comparison, and whether a NULL was among them.
pub(in crate::sql) struct Set {
    values: Vec<Value>,
    null: bool,
}

impl Set {
    /// The set of `values`, compared with an operand by `by`: sorted in their own
    /// type's order, the collation of `by` for TEXT, each kept once.
    pub(in crate::sql) fn of(mut values: Vec<Value>, by: &By, collations: &Collations) -> Set {
        let null = values.iter().any(Value::is_null);
        values.retain(|v| !v.is_null());
        let collation = match by {
            By::Index(collation) => collation.as_deref(),
            By::Numbers => None,
        };
        let cmp = |a: &Value, b: &Value| {
            collations
                .compare(collation, a, b)
                .expect("a column's values, of one type, in a collation the handle has")
        };
        values.sort_by(cmp);
        values.dedup_by(|a, b| cmp(a, b) == Ordering::Equal);
        Set { values, null }
    }

    /// Whether it holds no value, NULL or other: `IN` over no rows.
    pub(in crate::sql) fn is_empty(&self) -> bool {
        self.values.is_empty() && !self.null
    }

    /// Its values, NULLs left out, in the order of the comparison.
    pub(in crate::sql) fn values(&self) -> &[Value] {
        &self.values
    }

    /// `x IN (the set)`, `x` compared by `by`: a search.
    pub(in crate::sql) fn contains(
        &self,
        x: &Value,
        by: &By,
        span: Span,
        collations: &Collations,
    ) -> Fails<Option<bool>> {
        if self.is_empty() {
            return Ok(Some(false));
        }
        if x.is_null() {
            return Ok(None);
        }
        let (mut low, mut high) = (0, self.values.len());
        while low < high {
            let mid = (low + high) / 2;
            match order(by, &self.values[mid], x, span, collations)? {
                Some(Ordering::Less) => low = mid + 1,
                Some(Ordering::Greater) => high = mid,
                Some(Ordering::Equal) => return Ok(Some(true)),
                None => unreachable!("neither is NULL"),
            }
        }
        Ok(if self.null { None } else { Some(false) })
    }
}

/// How a quantified comparison compares (`docs/sql-quantified-plan.md`, section 4): its
/// operator, its quantifier and `by`, which travel as one value.
pub(in crate::sql) struct How<'a> {
    pub(in crate::sql) op: CompareOp,
    /// `ALL`, else `ANY`.
    pub(in crate::sql) all: bool,
    pub(in crate::sql) by: &'a By,
}

impl How<'_> {
    /// Whether `x op v` is TRUE, `x` and `v` not NULL.
    fn holds(&self, x: &Value, v: &Value, span: Span, collations: &Collations) -> Fails<bool> {
        let o = order(self.by, x, v, span, collations)?.expect("neither is NULL");
        Ok(holds(self.op, o))
    }

    /// Whether `x op v`, its comparison with one value, decides it: TRUE decides an `ANY`,
    /// FALSE an `ALL`. `None` where the comparison is NULL.
    pub(in crate::sql) fn decides(
        &self,
        x: &Value,
        v: &Value,
        span: Span,
        collations: &Collations,
    ) -> Fails<Option<bool>> {
        let o = order(self.by, x, v, span, collations)?;
        Ok(o.map(|o| holds(self.op, o) != self.all))
    }

    /// The answer where no value decided it: NULL if one comparison was NULL, else FALSE
    /// for `ANY` and TRUE for `ALL`, which is also the answer over no rows.
    pub(in crate::sql) fn undecided(&self, null: bool) -> Option<bool> {
        (!null).then_some(self.all)
    }
}

/// What an uncorrelated quantified comparison keeps of its subquery's values
/// (`docs/sql-quantified-plan.md`, section 6): the least and the greatest, whether a
/// NULL was among them, and whether there was a row. Gathered in one pass, nothing
/// sorted, nothing else held.
#[derive(Debug, Default)]
pub(in crate::sql) struct Edges {
    /// The least and the greatest that are not NULL, by the comparison's order: `None`
    /// for no such value.
    ends: Option<(Value, Value)>,
    /// Whether a NULL was among them.
    null: bool,
    /// Whether the subquery gave a row.
    rows: bool,
}

impl Edges {
    /// The edges of values as an index gives them (`docs/sql-new-reads-plan.md`, section
    /// 9): whether there was a row, whether a NULL was among them, and the least and the
    /// greatest that are not NULL.
    pub(in crate::sql) fn of(rows: bool, null: bool, ends: Option<(Value, Value)>) -> Edges {
        Edges { ends, null, rows }
    }

    /// Takes one more value, compared with the two ends in hand by the order
    /// [`Set::of`] sorts by: the collation of `by` for TEXT, the values' own type's
    /// order otherwise.
    pub(in crate::sql) fn take(&mut self, v: Value, by: &By, collations: &Collations) {
        self.rows = true;
        if v.is_null() {
            self.null = true;
            return;
        }
        let collation = match by {
            By::Index(collation) => collation.as_deref(),
            By::Numbers => None,
        };
        let cmp = |a: &Value, b: &Value| {
            collations
                .compare(collation, a, b)
                .expect("a column's values, of one type, in a collation the handle has")
        };
        match &mut self.ends {
            None => self.ends = Some((v.clone(), v)),
            Some((least, greatest)) => {
                if cmp(&v, least) == Ordering::Less {
                    *least = v;
                } else if cmp(&v, greatest) == Ordering::Greater {
                    *greatest = v;
                }
            }
        }
    }

    /// Whether the subquery gave a row.
    pub(in crate::sql) fn rows(&self) -> bool {
        self.rows
    }

    /// Whether a NULL was among the values.
    pub(in crate::sql) fn null(&self) -> bool {
        self.null
    }

    /// The least and the greatest value that are not NULL, if there is one.
    pub(in crate::sql) fn ends(&self) -> Option<(&Value, &Value)> {
        self.ends.as_ref().map(|(l, g)| (l, g))
    }

    /// `x op ANY` or `x op ALL` of the values, by `how` (section 4, "From the edges"):
    /// over no rows FALSE for `ANY` and TRUE for `ALL`, whatever `x`; then NULL for a
    /// NULL `x`; then the answer the least or the greatest decides, two comparisons at
    /// most; then NULL if a NULL was among the values, else FALSE for `ANY` and TRUE for
    /// `ALL`.
    pub(in crate::sql) fn answer(
        &self,
        x: &Value,
        how: &How<'_>,
        span: Span,
        collations: &Collations,
    ) -> Fails<Option<bool>> {
        if !self.rows {
            return Ok(Some(how.all));
        }
        if x.is_null() {
            return Ok(None);
        }
        let decided = match self.ends() {
            None => false,
            Some((least, greatest)) => {
                let holds = |v: &Value| how.holds(x, v, span, collations);
                match (how.op, how.all) {
                    // Some value is greater than `x` if the greatest is, and some smaller if
                    // the least is.
                    (CompareOp::Lt | CompareOp::LtEq, false) => holds(greatest)?,
                    (CompareOp::Gt | CompareOp::GtEq, false) => holds(least)?,
                    // Every value is greater than `x` if the least is, and every one
                    // smaller if the greatest is.
                    (CompareOp::Lt | CompareOp::LtEq, true) => !holds(least)?,
                    (CompareOp::Gt | CompareOp::GtEq, true) => !holds(greatest)?,
                    // Some value differs from `x`, and not every one equals it, if the
                    // least or the greatest differs.
                    (CompareOp::NotEq, false) => holds(least)? || holds(greatest)?,
                    (CompareOp::Eq, true) => !holds(least)? || !holds(greatest)?,
                    (CompareOp::Eq, false) | (CompareOp::NotEq, true) => {
                        unreachable!("`= ANY` and `<> ALL` are bound to `IN`")
                    }
                }
            }
        };
        if decided {
            return Ok(Some(!how.all));
        }
        Ok(how.undecided(self.null))
    }
}

/// What runs no subquery: the environment of what the planner evaluates.
struct NoSubqueries;

impl Subqueries for NoSubqueries {
    fn stopped(&self) -> bool {
        true
    }

    fn memory(&self) -> Option<&Memory<'_>> {
        None
    }

    fn scalar(&self, _: &Subquery, _: &[Value], _: &Env<'_>) -> Fails<Value> {
        unreachable!("nothing evaluated when the plan is made holds a subquery")
    }

    fn exists(&self, _: &Subquery, _: &[Value], _: &Env<'_>) -> Fails<bool> {
        unreachable!("nothing evaluated when the plan is made holds a subquery")
    }

    fn contains(
        &self,
        _: &Subquery,
        _: &Value,
        _: &By,
        _: Span,
        _: &[Value],
        _: &Env<'_>,
    ) -> Fails<Option<bool>> {
        unreachable!("nothing evaluated when the plan is made holds a subquery")
    }

    fn set(&self, _: &Subquery, _: &By, _: &[Value], _: &Env<'_>) -> Fails<Rc<Set>> {
        unreachable!("nothing evaluated when the plan is made holds a subquery")
    }

    fn edges(&self, _: &Subquery, _: &By, _: &[Value], _: &Env<'_>) -> Fails<Rc<Edges>> {
        unreachable!("nothing evaluated when the plan is made holds a subquery")
    }

    fn quantified(
        &self,
        _: &Subquery,
        _: &Value,
        _: &How<'_>,
        _: Span,
        _: &[Value],
        _: &Env<'_>,
    ) -> Fails<Option<bool>> {
        unreachable!("nothing evaluated when the plan is made holds a subquery")
    }

    fn derived(&self, _: &Derived) -> Result<Rc<Vec<Vec<Value>>>, Error> {
        unreachable!("nothing evaluated when the plan is made reads a source")
    }

    fn derived_each(&self, _: &Derived, _: &mut Each<'_>) -> Result<(), Error> {
        unreachable!("nothing evaluated when the plan is made reads a source")
    }

    fn row(&self, _: &Subquery, _: &[Value], _: &Env<'_>) -> Fails<Rc<Vec<Value>>> {
        unreachable!("nothing evaluated when the plan is made holds a subquery")
    }

    fn row_set(&self, _: &Subquery, _: &[By], _: &[Value], _: &Env<'_>) -> Fails<Rc<RowSet>> {
        unreachable!("nothing evaluated when the plan is made holds a subquery")
    }

    fn contains_row(
        &self,
        _: &Subquery,
        _: &[Value],
        _: &[By],
        _: Span,
        _: &[Value],
        _: &Env<'_>,
    ) -> Fails<Option<bool>> {
        unreachable!("nothing evaluated when the plan is made holds a subquery")
    }

    fn quantified_row(
        &self,
        _: &Subquery,
        _: &[Value],
        _: &RowHow<'_>,
        _: Span,
        _: &[Value],
        _: &Env<'_>,
    ) -> Fails<Option<bool>> {
        unreachable!("nothing evaluated when the plan is made holds a subquery")
    }
}

/// The value of `bound` for `row`, the source's values in the order of its columns,
/// in `env`.
pub(in crate::sql) fn eval<'a>(bound: &'a Bound, row: &'a [Value], env: &Env<'a>) -> Evaluated<'a> {
    let form: Form = match bound {
        Bound::Const(value) => return Ok(Cow::Borrowed(value)),
        Bound::Column(i) => return Ok(Cow::Borrowed(&row[*i])),
        Bound::Outer(k) => return Ok(Cow::Borrowed(&env.outer[*k])),
        Bound::Not(_) => not,
        Bound::Negate { .. } => negate,
        Bound::Logical { .. } => logical,
        Bound::Compare { .. } => compare,
        Bound::Between { .. } => between,
        Bound::In { .. } => in_list,
        Bound::IsNull { .. } => is_null,
        Bound::IsBoolean { .. } => is_boolean,
        Bound::Arithmetic { .. } => arithmetic,
        Bound::Cast { .. } => cast,
        Bound::Call { .. } => call,
        Bound::Like { .. } => like,
        Bound::Scalar(_) => scalar,
        Bound::Exists(_) => exists,
        Bound::InSubquery { .. } => in_subquery,
        Bound::Quantified { .. } => quantified,
        Bound::Row(_) => row_form,
    };
    form(bound, row, env)
}

/// Whether `bound` is TRUE for `row`: what `WHERE` keeps.
pub(in crate::sql) fn is_true(bound: &Bound, row: &[Value], env: &Env<'_>) -> Fails<bool> {
    Ok(truth(&*eval(bound, row, env)?) == Some(true))
}

/// A BOOLEAN or NULL as a truth value: `None` for NULL. The binder lets nothing else
/// reach a place that takes one.
fn truth(value: &Value) -> Option<bool> {
    match value {
        Value::Boolean(b) => Some(*b),
        _ => {
            debug_assert!(value.is_null(), "not a truth value: {value:?}");
            None
        }
    }
}

/// A truth value as a value: NULL for `None`.
fn boolean<'a>(truth: Option<bool>) -> Evaluated<'a> {
    Ok(Cow::Owned(truth.map_or(Value::Null, Value::Boolean)))
}

fn not<'a>(bound: &'a Bound, row: &'a [Value], env: &Env<'a>) -> Evaluated<'a> {
    let Bound::Not(operand) = bound else {
        unreachable!("not() is given NOT");
    };
    let value = eval(operand, row, env)?;
    boolean(truth(&value).map(|b| !b))
}

fn negate<'a>(bound: &'a Bound, row: &'a [Value], env: &Env<'a>) -> Evaluated<'a> {
    let Bound::Negate { operand, span } = bound else {
        unreachable!("negate() is given a negation");
    };
    let value = match &*eval(operand, row, env)? {
        Value::Integer(i) => Value::Integer(i.checked_neg().ok_or_else(|| overflow(*span))?),
        Value::Real(r) => Value::Real(-r),
        Value::Null => Value::Null,
        _ => return Err(not_a_number(*span)),
    };
    Ok(Cow::Owned(value))
}

/// `AND` is FALSE if any operand is, else NULL if any is, else TRUE; `OR` the same
/// with TRUE and FALSE swapped. Each stops at the first operand that decides it.
fn logical<'a>(bound: &'a Bound, row: &'a [Value], env: &Env<'a>) -> Evaluated<'a> {
    let Bound::Logical { op, operands } = bound else {
        unreachable!("logical() is given AND or OR");
    };
    let decides = *op == LogicalOp::Or;
    let mut null = false;
    for operand in operands {
        match truth(&*eval(operand, row, env)?) {
            Some(b) if b == decides => return boolean(Some(decides)),
            Some(_) => {}
            None => null = true,
        }
    }
    boolean(if null { None } else { Some(!decides) })
}

fn compare<'a>(bound: &'a Bound, row: &'a [Value], env: &Env<'a>) -> Evaluated<'a> {
    let Bound::Compare {
        op,
        left,
        right,
        by,
        span,
    } = bound
    else {
        unreachable!("compare() is given a comparison");
    };
    let l = eval(left, row, env)?;
    let r = eval(right, row, env)?;
    let order = order(by, &l, &r, *span, env.collations)?;
    boolean(order.map(|o| holds(*op, o)))
}

/// Whether `op` holds of two values in the order `o`.
fn holds(op: CompareOp, o: Ordering) -> bool {
    match op {
        CompareOp::Eq => o == Ordering::Equal,
        CompareOp::NotEq => o != Ordering::Equal,
        CompareOp::Lt => o == Ordering::Less,
        CompareOp::LtEq => o != Ordering::Greater,
        CompareOp::Gt => o == Ordering::Greater,
        CompareOp::GtEq => o != Ordering::Less,
    }
}

/// How `a` and `b` compare by `by`: `None` if either is NULL. Two values of one type
/// compare by `Collations::compare`, the order of the indexes of `tables`.
pub(in crate::sql) fn order(
    by: &By,
    a: &Value,
    b: &Value,
    span: Span,
    collations: &Collations,
) -> Fails<Option<Ordering>> {
    if a.is_null() || b.is_null() {
        return Ok(None);
    }
    let order = match (by, a, b) {
        (By::Numbers, Value::Integer(i), Value::Real(r)) => Some(integer_against_real(*i, *r)),
        (By::Numbers, Value::Real(r), Value::Integer(i)) => {
            Some(integer_against_real(*i, *r).reverse())
        }
        (By::Numbers, _, _) => None,
        (By::Index(collation), _, _) => collations.compare(collation.as_deref(), a, b),
    };
    // The binder lets only values that compare reach here.
    match order {
        Some(order) => Ok(Some(order)),
        None => Err(Box::new(Error::Evaluation {
            what: "values that do not compare",
            span,
        })),
    }
}

/// How the INTEGER `i` compares with the REAL `r`, exactly, as numbers: `i` stands
/// where the REAL of its exact value would in the REAL order (`f64::total_cmp`), 0 as
/// the positive zero. So `0 = 0.0`, `0 > -0.0`, and an INTEGER is below a NaN with its
/// sign clear and above one with it set. Nothing is converted to the other type.
pub(in crate::sql) fn integer_against_real(i: i64, r: f64) -> Ordering {
    if r.is_nan() {
        return if r.is_sign_negative() {
            Ordering::Greater
        } else {
            Ordering::Less
        };
    }
    // 2^63, exactly: every INTEGER is below it, and at or above its negation.
    const TWO_63: f64 = 9_223_372_036_854_775_808.0;
    if r >= TWO_63 {
        return Ordering::Less;
    }
    if r < -TWO_63 {
        return Ordering::Greater;
    }
    let whole = r.trunc();
    // A whole number in [-2^63, 2^63), so exactly an `i64`.
    let whole_int = whole as i64;
    match i.cmp(&whole_int) {
        Ordering::Equal => {}
        other => return other,
    }
    // `i` is the whole part: the fraction decides, and at zero the sign.
    let fraction = r - whole;
    if fraction > 0.0 {
        Ordering::Less
    } else if fraction < 0.0 || r.is_sign_negative() && r == 0.0 {
        Ordering::Greater
    } else {
        Ordering::Equal
    }
}

/// `x BETWEEN low AND high`: `x >= low AND x <= high`, `x` evaluated once.
fn between<'a>(bound: &'a Bound, row: &'a [Value], env: &Env<'a>) -> Evaluated<'a> {
    let Bound::Between {
        operand,
        low,
        high,
        negated,
        by,
        span,
    } = bound
    else {
        unreachable!("between() is given a BETWEEN");
    };
    let x = eval(operand, row, env)?;
    let lo = eval(low, row, env)?;
    let above = order(&by[0], &x, &lo, *span, env.collations)?.map(|o| o != Ordering::Less);
    let within = if above == Some(false) {
        Some(false)
    } else {
        let hi = eval(high, row, env)?;
        let below = order(&by[1], &x, &hi, *span, env.collations)?.map(|o| o != Ordering::Greater);
        match (above, below) {
            (_, Some(false)) => Some(false),
            (Some(true), Some(true)) => Some(true),
            _ => None,
        }
    };
    boolean(within.map(|b| b != *negated))
}

/// `x IN (list)`: TRUE if `x = e` is TRUE for an element, else NULL if `x` or an
/// element is NULL, else FALSE; FALSE for an empty list, whatever `x` is. A list of
/// `SEARCHED_FROM` elements or more, constants alone, is searched, sorted when the first
/// value reaches it, with the same answer (`docs/sql-in-list-plan.md`, section 3).
fn in_list<'a>(bound: &'a Bound, row: &'a [Value], env: &Env<'a>) -> Evaluated<'a> {
    let Bound::In {
        operand,
        list,
        negated,
        span,
    } = bound
    else {
        unreachable!("in_list() is given an IN");
    };
    if list.is_empty() {
        return boolean(Some(*negated));
    }
    let x = eval(operand, row, env)?;
    if x.is_null() {
        return boolean(None);
    }
    if list.len() >= searched_from()
        && let Some(searched) = list.searched(env.collations)
    {
        let found = searched.contains(&x, *span, env.collations)?;
        return boolean(found.map(|b| b != *negated));
    }
    let mut null = false;
    for (element, by) in list.iter() {
        let e = eval(element, row, env)?;
        match order(by, &x, &e, *span, env.collations)? {
            Some(Ordering::Equal) => return boolean(Some(!*negated)),
            Some(_) => {}
            None => null = true,
        }
    }
    boolean(if null { None } else { Some(*negated) })
}

fn is_null<'a>(bound: &'a Bound, row: &'a [Value], env: &Env<'a>) -> Evaluated<'a> {
    let Bound::IsNull { operand, negated } = bound else {
        unreachable!("is_null() is given IS NULL");
    };
    let value = eval(operand, row, env)?;
    boolean(Some(value.is_null() != *negated))
}

fn is_boolean<'a>(bound: &'a Bound, row: &'a [Value], env: &Env<'a>) -> Evaluated<'a> {
    let Bound::IsBoolean {
        operand,
        value,
        negated,
    } = bound
    else {
        unreachable!("is_boolean() is given IS TRUE or IS FALSE");
    };
    let v = eval(operand, row, env)?;
    boolean(Some((truth(&v) == Some(*value)) != *negated))
}

fn arithmetic<'a>(bound: &'a Bound, row: &'a [Value], env: &Env<'a>) -> Evaluated<'a> {
    let Bound::Arithmetic {
        op,
        left,
        right,
        span,
    } = bound
    else {
        unreachable!("arithmetic() is given an operator of arithmetic");
    };
    let l = eval(left, row, env)?;
    let r = eval(right, row, env)?;
    Ok(Cow::Owned(apply(*op, &l, &r, *span)?))
}

/// `a op b`. INTEGERs give an INTEGER, and an error for a result outside `i64` or a
/// division by zero; `/` drops the fraction, toward zero. With a REAL, the INTEGER
/// becomes the nearest REAL and the result is IEEE 754's, which never fails.
fn apply(op: ArithmeticOp, a: &Value, b: &Value, span: Span) -> Fails<Value> {
    Ok(match (a, b) {
        (Value::Null, _) | (_, Value::Null) => Value::Null,
        (Value::Integer(x), Value::Integer(y)) => Value::Integer(integer(op, *x, *y, span)?),
        (Value::Integer(x), Value::Real(y)) => Value::Real(real(op, *x as f64, *y)),
        (Value::Real(x), Value::Integer(y)) => Value::Real(real(op, *x, *y as f64)),
        (Value::Real(x), Value::Real(y)) => Value::Real(real(op, *x, *y)),
        _ => return Err(not_a_number(span)),
    })
}

fn integer(op: ArithmeticOp, x: i64, y: i64, span: Span) -> Fails<i64> {
    let result = match op {
        ArithmeticOp::Add => x.checked_add(y),
        ArithmeticOp::Subtract => x.checked_sub(y),
        ArithmeticOp::Multiply => x.checked_mul(y),
        ArithmeticOp::Divide if y == 0 => {
            return Err(Box::new(Error::Evaluation {
                what: "division by zero",
                span,
            }));
        }
        ArithmeticOp::Divide => x.checked_div(y),
    };
    result.ok_or_else(|| overflow(span))
}

fn real(op: ArithmeticOp, x: f64, y: f64) -> f64 {
    match op {
        ArithmeticOp::Add => x + y,
        ArithmeticOp::Subtract => x - y,
        ArithmeticOp::Multiply => x * y,
        ArithmeticOp::Divide => x / y,
    }
}

fn overflow(span: Span) -> Box<Error> {
    Box::new(Error::Evaluation {
        what: "integer overflow",
        span,
    })
}

/// What the binder lets through cannot be other than a number, but should it be.
fn not_a_number(span: Span) -> Box<Error> {
    Box::new(Error::Evaluation {
        what: "a value that is not a number",
        span,
    })
}

fn cast<'a>(bound: &'a Bound, row: &'a [Value], env: &Env<'a>) -> Evaluated<'a> {
    let Bound::Cast { operand, to, span } = bound else {
        unreachable!("cast() is given a cast");
    };
    let value = eval(operand, row, env)?;
    if value.type_of() == Some(*to) {
        return Ok(value);
    }
    Ok(Cow::Owned(cast::value(&value, *to, *span)?))
}

/// A call (`docs/sql-functions-plan.md`, section 6): its arguments evaluated from left
/// to right, all of them, then NULL if one is NULL, else the function run once, by one
/// call that does not recurse. `coalesce` stops at its first argument that is not
/// NULL; `nullif` runs with a NULL second argument, and gives its first. Whatever the
/// function, a result longer than `MAX_TEXT` is `a value too long`. This frame is on
/// the stack once for each level of nested calls, so it holds no function's work.
fn call<'a>(bound: &'a Bound, row: &'a [Value], env: &Env<'a>) -> Evaluated<'a> {
    let Bound::Call {
        function,
        args,
        by,
        span,
    } = bound
    else {
        unreachable!("call() is given a call");
    };
    if *function == Function::Coalesce {
        for arg in args {
            let value = eval(arg, row, env)?;
            if !value.is_null() {
                return within(value, *span);
            }
        }
        return Ok(Cow::Owned(Value::Null));
    }
    let mut values = Vec::with_capacity(args.len());
    for arg in args {
        values.push(eval(arg, row, env)?);
    }
    if *function == Function::Nullif {
        let by = by
            .as_deref()
            .expect("the binder gives `nullif` how it compares");
        return within(nullif(values, by, *span, env.collations)?, *span);
    }
    if values.iter().any(|v| v.is_null()) {
        return Ok(Cow::Owned(Value::Null));
    }
    within(Cow::Owned(func::run(*function, &values, *span)?), *span)
}

/// A call's result, or `a value too long` at `span` if it is longer than `MAX_TEXT`.
fn within(value: Cow<'_, Value>, span: Span) -> Evaluated<'_> {
    if text::too_long(&value) {
        return Err(Box::new(Error::Evaluation {
            what: "a value too long",
            span,
        }));
    }
    Ok(value)
}

/// `nullif(a, b)`: NULL if `a = b` is TRUE, else `a`, so NULL for a NULL `a` and `a`
/// for a NULL `b`.
fn nullif<'a>(
    mut values: Vec<Cow<'a, Value>>,
    by: &By,
    span: Span,
    collations: &Collations,
) -> Evaluated<'a> {
    let (Some(b), Some(a)) = (values.pop(), values.pop()) else {
        unreachable!("`nullif` has two arguments");
    };
    match order(by, &a, &b, span, collations)? {
        Some(Ordering::Equal) => Ok(Cow::Owned(Value::Null)),
        _ => Ok(a),
    }
}

/// `value [NOT] LIKE pattern [ESCAPE escape]` (`docs/sql-functions-plan.md`, section
/// 8): the value, the pattern and the escape evaluated, in that order, all three; NULL
/// if one is NULL, before the pattern is read; then the pattern read, unless it was when
/// the plan was made, and matched. `NOT LIKE` is the `NOT` of `LIKE`.
fn like<'a>(bound: &'a Bound, row: &'a [Value], env: &Env<'a>) -> Evaluated<'a> {
    let Bound::Like {
        value,
        pattern,
        negated,
        collation,
        span,
    } = bound
    else {
        unreachable!("like() is given a LIKE");
    };
    let v = eval(value, row, env)?;
    let matched = match &**pattern {
        Pattern::Read(parts) => like::run(&v, parts, collation, env, *span)?,
        Pattern::Operands { pattern, escape } => {
            let p = eval(pattern, row, env)?;
            let e = match escape {
                Some(escape) => Some(eval(escape, row, env)?),
                None => None,
            };
            like::read_and_run(&v, &p, e.as_deref(), collation, env, *span)?
        }
    };
    boolean(matched.map(|m| m != *negated))
}

/// A scalar subquery (`docs/sql-subqueries-plan.md`, section 4): run by the executor
/// when this is reached, and not before.
fn scalar<'a>(bound: &'a Bound, row: &'a [Value], env: &Env<'a>) -> Evaluated<'a> {
    let Bound::Scalar(subquery) = bound else {
        unreachable!("scalar() is given a scalar subquery");
    };
    Ok(Cow::Owned(env.subqueries.scalar(subquery, row, env)?))
}

/// `EXISTS (subquery)`: TRUE or FALSE, never NULL.
fn exists<'a>(bound: &'a Bound, row: &'a [Value], env: &Env<'a>) -> Evaluated<'a> {
    let Bound::Exists(subquery) = bound else {
        unreachable!("exists() is given EXISTS");
    };
    boolean(Some(env.subqueries.exists(subquery, row, env)?))
}

/// `x [NOT] IN (subquery)`: `x` evaluated once, then the subquery run even where `x` is
/// NULL, since whether it gives a row decides between NULL and FALSE. `NOT IN` is the
/// negation, NULL staying NULL.
fn in_subquery<'a>(bound: &'a Bound, row: &'a [Value], env: &Env<'a>) -> Evaluated<'a> {
    let Bound::InSubquery {
        operand,
        subquery,
        by,
        negated,
        span,
    } = bound
    else {
        unreachable!("in_subquery() is given IN (subquery)");
    };
    let x = eval(operand, row, env)?;
    let found = env.subqueries.contains(subquery, &x, by, *span, row, env)?;
    boolean(found.map(|b| b != *negated))
}

/// A form over row values (`docs/sql-row-values-plan.md`, sections 4 and 6): the function
/// of the form picked, and one call, as [`eval`] does.
fn row_form<'a>(bound: &'a Bound, row: &'a [Value], env: &Env<'a>) -> Evaluated<'a> {
    let Bound::Row(form) = bound else {
        unreachable!("row_form() is given a form over rows");
    };
    let form: &'a RowForm = form;
    let function: OfRows = match form {
        RowForm::Compare { .. } => row_compare,
        RowForm::Between { .. } => row_between,
        RowForm::In { .. } => row_in,
        RowForm::InSubquery { .. } => row_in_subquery,
        RowForm::Quantified { .. } => row_quantified,
        RowForm::Element(_) => row_element,
    };
    function(form, row, env)
}

/// The operand of a form over rows of a subquery, each element evaluated once, from the
/// left.
fn operand_values(operand: &[Bound], row: &[Value], env: &Env<'_>) -> Fails<Vec<Value>> {
    let mut x = Vec::with_capacity(operand.len());
    for element in operand {
        x.push(eval(element, row, env)?.into_owned());
    }
    Ok(x)
}

/// `(x1, ...) [NOT] IN (subquery)` (`docs/sql-row-values-plan.md`, section 6): the
/// operand's elements, each once, then the subquery, run even where an element is NULL.
fn row_in_subquery<'a>(form: &'a RowForm, row: &'a [Value], env: &Env<'a>) -> Evaluated<'a> {
    let RowForm::InSubquery {
        operand,
        subquery,
        by,
        negated,
        span,
    } = form
    else {
        unreachable!("row_in_subquery() is given IN (subquery) of a row");
    };
    let x = operand_values(operand, row, env)?;
    let found = (env.subqueries).contains_row(subquery, &x, by, *span, row, env)?;
    boolean(found.map(|b| b != *negated))
}

/// `(x1, ...) op ANY (subquery)` or `ALL`: the operand's elements, each once, then the
/// subquery, run even where an element is NULL.
fn row_quantified<'a>(form: &'a RowForm, row: &'a [Value], env: &Env<'a>) -> Evaluated<'a> {
    let RowForm::Quantified {
        operand,
        op,
        all,
        subquery,
        by,
        span,
    } = form
    else {
        unreachable!("row_quantified() is given a quantified comparison of a row");
    };
    let x = operand_values(operand, row, env)?;
    let how = RowHow {
        op: *op,
        all: *all,
        by,
    };
    boolean(
        env.subqueries
            .quantified_row(subquery, &x, &how, *span, row, env)?,
    )
}

/// A column of a row subquery's one row: the subquery run when the first of its elements
/// is reached for the row in hand, and its row kept for the others.
fn row_element<'a>(form: &'a RowForm, row: &'a [Value], env: &Env<'a>) -> Evaluated<'a> {
    let RowForm::Element(element) = form else {
        unreachable!("row_element() is given a row subquery's element");
    };
    let values = env.subqueries.row(&element.subquery, row, env)?;
    Ok(Cow::Owned(values[element.column].clone()))
}

/// `(l1, ...) op (r1, ...)`, `op` one of `<`, `<=`, `>` and `>=`: the pairs from the left,
/// the left element then the right, until one is not equal, which decides: NULL if it
/// holds a NULL, else `op` of its order. Every pair equal, `op` of equal.
fn row_compare<'a>(form: &'a RowForm, row: &'a [Value], env: &Env<'a>) -> Evaluated<'a> {
    let RowForm::Compare {
        op,
        left,
        right,
        by,
        span,
    } = form
    else {
        unreachable!("row_compare() is given a comparison of rows");
    };
    for ((l, r), by) in left.iter().zip(right).zip(by) {
        let l = eval(l, row, env)?;
        let r = eval(r, row, env)?;
        match order(by, &l, &r, *span, env.collations)? {
            Some(Ordering::Equal) => {}
            Some(o) => return boolean(Some(holds(*op, o))),
            None => return boolean(None),
        }
    }
    boolean(Some(holds(*op, Ordering::Equal)))
}

/// `(x1, ...) [NOT] BETWEEN (l1, ...) AND (h1, ...)`: `x >= low AND x <= high`, each
/// compared as [`row_compare`] compares, but each of `x`'s elements evaluated at most once,
/// when the first pair that needs it is reached, and kept for the other bound; the high
/// bound not reached where `x >= low` is FALSE.
fn row_between<'a>(form: &'a RowForm, row: &'a [Value], env: &Env<'a>) -> Evaluated<'a> {
    let RowForm::Between {
        operand,
        low,
        high,
        negated,
        span,
    } = form
    else {
        unreachable!("row_between() is given a BETWEEN of rows");
    };
    let mut x: Vec<Option<Cow<'a, Value>>> = vec![None; operand.len()];
    let lower = row_side(CompareOp::GtEq, operand, &mut x, low, *span, row, env)?;
    if lower == Some(false) {
        return boolean(Some(*negated));
    }
    let upper = row_side(CompareOp::LtEq, operand, &mut x, high, *span, row, env)?;
    let within = match (lower, upper) {
        (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    };
    boolean(within.map(|w| w != *negated))
}

/// The operand of a row `BETWEEN`, its elements evaluated so far in `x`, against one bound
/// by `op`: the pairs from the left, the operand's element (evaluated if it has not been)
/// then the bound's, until one is not equal, which decides.
fn row_side<'a>(
    op: CompareOp,
    operand: &'a [Bound],
    x: &mut [Option<Cow<'a, Value>>],
    bound: &'a [(Bound, By)],
    span: Span,
    row: &'a [Value],
    env: &Env<'a>,
) -> Fails<Option<bool>> {
    for (i, (r, by)) in bound.iter().enumerate() {
        if x[i].is_none() {
            x[i] = Some(eval(&operand[i], row, env)?);
        }
        let l = x[i].as_ref().expect("evaluated");
        let r = eval(r, row, env)?;
        match order(by, l, &r, span, env.collations)? {
            Some(Ordering::Equal) => {}
            Some(o) => return Ok(Some(holds(op, o))),
            None => return Ok(None),
        }
    }
    Ok(Some(holds(op, Ordering::Equal)))
}

/// `(x1, ...) [NOT] IN ((e11, ...), ...)`: FALSE for an empty list, nothing evaluated.
/// Else the operand's elements, each once, from the left; then each row of the list in
/// turn, its elements from the left until a pair is FALSE; TRUE at the first row every
/// pair of which is TRUE. Else NULL if a row's comparison was NULL, else FALSE.
fn row_in<'a>(form: &'a RowForm, row: &'a [Value], env: &Env<'a>) -> Evaluated<'a> {
    let RowForm::In {
        operand,
        list,
        negated,
        span,
    } = form
    else {
        unreachable!("row_in() is given an IN of rows");
    };
    if list.is_empty() {
        return boolean(Some(*negated));
    }
    let mut x = Vec::with_capacity(operand.len());
    for element in operand {
        x.push(eval(element, row, env)?);
    }
    let mut null = false;
    for elements in list {
        match row_equals(&x, elements, row, env, *span)? {
            Some(true) => return boolean(Some(!*negated)),
            Some(false) => {}
            None => null = true,
        }
    }
    boolean(if null { None } else { Some(*negated) })
}

/// Whether the row `x`, evaluated, equals the row `elements`, each evaluated from the left
/// and compared by its `By` with `x`'s element of its position until a pair is FALSE: the
/// `AND` of the pairs.
fn row_equals(
    x: &[Cow<'_, Value>],
    elements: &[(Bound, By)],
    row: &[Value],
    env: &Env<'_>,
    span: Span,
) -> Fails<Option<bool>> {
    let mut null = false;
    for (x, (element, by)) in x.iter().zip(elements) {
        let e = eval(element, row, env)?;
        match order(by, x, &e, span, env.collations)? {
            Some(Ordering::Equal) => {}
            Some(_) => return Ok(Some(false)),
            None => null = true,
        }
    }
    Ok(if null { None } else { Some(true) })
}

/// `x op ANY (subquery)` or `x op ALL (subquery)` (`docs/sql-quantified-plan.md`,
/// section 6): `x` evaluated once, then the subquery run even where `x` is NULL, since
/// whether it gives a row decides between NULL and the answer over no rows.
fn quantified<'a>(bound: &'a Bound, row: &'a [Value], env: &Env<'a>) -> Evaluated<'a> {
    let Bound::Quantified { operand, rest: q } = bound else {
        unreachable!("quantified() is given a quantified comparison");
    };
    let x = eval(operand, row, env)?;
    let how = How {
        op: q.op,
        all: q.all,
        by: &q.by,
    };
    boolean(
        env.subqueries
            .quantified(&q.subquery, &x, &how, q.span, row, env)?,
    )
}
