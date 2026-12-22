//! Running a subquery (`docs/sql-subqueries-plan.md`, sections 4 and 7): the one place
//! the executor knows one. The evaluator meets a subquery and calls the [`Runner`]
//! through the trait object of its environment; a run is the subquery's node executed
//! as a statement's query is, on the same transaction, with the same factor and its own
//! budget of held tables, and its own captured values.
//!
//! - **Lazily**: a subquery is run when the evaluation of an expression reaches it, and
//!   not before; one that no row reaches is not run.
//! - **How often**: an uncorrelated one at most once a statement, its result kept by
//!   its number, wherever it stands, inside a correlated one too; a correlated scalar,
//!   `EXISTS`, `IN` or quantified comparison once for each set of the values it captures
//!   (and of an `IN`'s or a quantified comparison's operand), its answer kept by them, up to
//!   [`KEPT_RUNS`] a subquery of [`KEPT_BYTES`] each (`docs/sql-subquery-joins-plan.md`,
//!   section 14). What is kept is in memory, outside the budget of held tables. A run that
//!   fails keeps nothing, and fails the statement.
//! - **What a form asks for**: a scalar two rows at most, the second its error;
//!   `EXISTS` one row; a correlated `IN` rows until one equals the operand; an
//!   uncorrelated `IN` every row, kept as a set. A quantified comparison
//!   (`docs/sql-quantified-plan.md`, section 6), correlated, rows until one decides it,
//!   or one row for a NULL operand; uncorrelated, every row, kept as its edges: the
//!   least value, the greatest, whether a NULL was among them and whether there was a
//!   row.
//! - **Rows** (`docs/sql-row-values-plan.md`, section 6): a row subquery two rows at
//!   most, the second its error, and its one row kept, an uncorrelated one's by its
//!   number, a correlated one's with the captured values it was run for (the last), so
//!   that its elements reached for one row run it once; an uncorrelated `IN` or
//!   quantified comparison of a row every row, kept as a [`RowSet`]; a correlated one
//!   rows until one decides it.
//! - **A subquery in `FROM`** (`docs/sql-from-rows-plan.md`) that a block run once reads first
//!   hands each row on as it is made, nothing kept, and stops when that block does; one read
//!   later in the loops, or in a block run for each row, is run once and its rows kept. No more
//!   than [`OPEN`] hand their rows on at a time.
//! - **No borrow of what is kept is held across a run**, since runs nest, 16 deep at
//!   most: the evaluator calls the executor, which calls the evaluator.

use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};
use std::ops::ControlFlow;
use std::rc::Rc;

use sqlparse::Span;

use super::join::held_bytes;
use super::memory::{Charge, Memory};
use super::{Each, Limits, note, query_each, union};
use crate::engine::{Connector, StopFlag, StopReason};
use crate::model::tables::{Tx, Value};
use crate::sql::Error;
use crate::sql::expr::CompareOp;
use crate::sql::expr::eval::{
    Edges, Env, How, RowHow, RowSet, Set, Subqueries, compare_rows, eval, order,
};
use crate::sql::expr::{By, Capture, Fails, Subquery};
use crate::sql::plan::{Derived, EdgesRead, Node, Source};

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
    /// A row subquery's one row (`docs/sql-row-values-plan.md`, section 6).
    Row(Rc<Vec<Value>>),
    /// The rows of an `IN` or a quantified comparison of a row.
    RowSet(Rc<RowSet>),
}

/// A correlated row subquery's last row: the captured values it was run for, and its row.
type LastRow = (Vec<Value>, Rc<Vec<Value>>);

/// The answers a correlated subquery keeps, at most (`docs/sql-subquery-joins-plan.md`,
/// section 14): past them nothing more is kept and nothing is dropped. Not measured
/// (assumption 15).
pub(in crate::sql) const KEPT_RUNS: usize = 1_024;

/// The bytes of a key and an answer together past which an answer is not kept: not
/// measured (assumption 15).
pub(in crate::sql) const KEPT_BYTES: usize = 1_024;

/// The most subqueries in `FROM` that hand their rows on at a time
/// (`docs/sql-from-rows-plan.md`, section 4); past them one is run and its rows kept, as all
/// were. The frames of one handing its rows on lie beneath the query around it, its filter, its
/// items and every subquery those run, so that the depth of `FROM` and the depth of the
/// expressions add up. Up to 3, no shape took more stack than before (in steps of 64 KiB); 4 took
/// 512 KiB and no limit 640, where `depth` holds the layer to 448. 2 keeps a margin (assumption
/// 5, kept at step 4's gate, the user's decision, 22 December 2026).
pub(in crate::sql) const OPEN: usize = 2;

/// What a correlated run gave, kept by its captured values (section 14): a scalar's value,
/// whether an `EXISTS` found a row, an `IN`'s or a quantified comparison's answer.
#[derive(Clone)]
enum Answer {
    Scalar(Value),
    Exists(bool),
    Truth(Option<bool>),
}

/// The key of a run: each captured value, and an operand where one is given, as a type's
/// tag and its bytes, a REAL's bits, so that two keys are equal only where every value is
/// the same value: `-0.0` is not `0.0`, a NaN is itself. `None` for a key no answer could be
/// kept beside ([`KEPT_BYTES`] less the least an answer holds), measured before a byte is
/// copied, so that a long TEXT or BLOB captured is not copied for nothing (the review's).
pub(super) fn key_of(outer: &[Value], operand: Option<&Value>) -> Option<Vec<u8>> {
    let mut bytes = 0;
    for value in outer.iter().chain(operand) {
        bytes += match value {
            Value::Null => 1,
            Value::Integer(_) | Value::Real(_) => 9,
            Value::Boolean(_) => 2,
            Value::Text(t) => 9 + t.len(),
            Value::Blob(b) => 9 + b.len(),
            // None is captured: no expression reads one.
            Value::Stored(_) => return None,
        };
        if bytes > KEPT_BYTES - LEAST_ANSWER {
            return None;
        }
    }
    let mut key = Vec::with_capacity(bytes);
    for value in outer.iter().chain(operand) {
        match value {
            Value::Null => key.push(0),
            Value::Integer(i) => {
                key.push(1);
                key.extend(i.to_le_bytes());
            }
            Value::Real(r) => {
                key.push(2);
                key.extend(r.to_bits().to_le_bytes());
            }
            Value::Boolean(b) => key.extend([3, u8::from(*b)]),
            Value::Text(t) => {
                key.push(4);
                key.extend((t.len() as u64).to_le_bytes());
                key.extend(t.as_bytes());
            }
            Value::Blob(b) => {
                key.push(5);
                key.extend((b.len() as u64).to_le_bytes());
                key.extend(b);
            }
            Value::Stored(_) => return None,
        }
    }
    Some(key)
}

/// The bytes an answer holds at least, beside its key's.
const LEAST_ANSWER: usize = 16;

/// The bytes an answer holds, beside its key's.
fn answer_bytes(answer: &Answer) -> usize {
    match answer {
        Answer::Scalar(Value::Text(t)) => LEAST_ANSWER + t.len(),
        Answer::Scalar(Value::Blob(b)) => LEAST_ANSWER + b.len(),
        _ => LEAST_ANSWER,
    }
}

/// What runs a statement's subqueries: the transaction, the limits of a run, and what
/// each uncorrelated subquery gave, by its number.
pub(super) struct Runner<'t, C: Connector> {
    tx: &'t Tx<C>,
    /// The flag that stops the statement: the transaction's, held here, and not by reference,
    /// since every row asks.
    stop: Option<StopFlag>,
    /// The bytes of the rows the statement holds, where they have a limit
    /// (`docs/sql-stop-plan.md`, section 6).
    memory: Option<Memory<'t>>,
    limits: Limits,
    /// How many subqueries in `FROM` are handing their rows on.
    open: Cell<usize>,
    /// In a debug build, the subqueries in `FROM` that handed their rows on and ended with no
    /// error since the last error of any: none is asked for again (`Runner::failed`).
    ended: RefCell<BTreeSet<usize>>,
    kept: RefCell<HashMap<usize, Kept>>,
    /// A correlated row subquery's last row, by its number, with the captured values it
    /// was run for.
    last: RefCell<HashMap<usize, LastRow>>,
    /// A correlated subquery's answers, by its number, each by its run's key.
    answers: RefCell<HashMap<usize, HashMap<Vec<u8>, Answer>>>,
}

impl<'t, C: Connector> Runner<'t, C> {
    /// `most` is the most bytes the rows the statement holds may take.
    pub(super) fn new(tx: &'t Tx<C>, limits: Limits, most: u64) -> Self {
        let stop = tx.stop_flag();
        Self {
            tx,
            stop: stop.cloned(),
            memory: Memory::of(stop, most, StopReason::Memory),
            limits,
            open: Cell::new(0),
            ended: RefCell::new(BTreeSet::new()),
            kept: RefCell::new(HashMap::new()),
            last: RefCell::new(HashMap::new()),
            answers: RefCell::new(HashMap::new()),
        }
    }

    /// What the correlated subquery `id` answered for `key`, if it is kept: a run saved.
    fn answered(&self, id: usize, key: &[u8]) -> Option<Answer> {
        let answer = self.answers.borrow().get(&id)?.get(key).cloned();
        if answer.is_some() {
            note::saved();
        }
        answer
    }

    /// `answer` kept for `key` of the correlated subquery `id`, where it has fewer than
    /// [`KEPT_RUNS`] and the two are no larger than [`KEPT_BYTES`].
    fn keep_answer(&self, id: usize, key: Vec<u8>, answer: Answer) {
        if key.len() + answer_bytes(&answer) > KEPT_BYTES {
            return;
        }
        let mut answers = self.answers.borrow_mut();
        let kept = answers.entry(id).or_default();
        if kept.len() < KEPT_RUNS {
            kept.insert(key, answer);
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
        if let Some(memory) = &self.memory {
            // Kept to the statement's end, and so never given back.
            memory.take(match &kept {
                Kept::Set(set) => held_bytes(set.values()),
                Kept::Rows(rows) => rows.iter().map(|row| held_bytes(row)).sum(),
                Kept::RowSet(set) => set.rows().map(|row| held_bytes(row)).sum(),
                _ => 0,
            });
        }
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
        self.run_captured(subquery, outer, env, each)
    }

    /// One run of `subquery` with the captured values `outer`, its result rows given to
    /// `each`, which can stop them. A compound is handed to [`union::rows`] here, and not
    /// through [`query_each`], whose frame would then sit under each of its arms' too, at
    /// every level of subqueries that are compounds (`docs/sql-union-plan.md`, section 8).
    fn run_captured(
        &self,
        subquery: &Subquery,
        outer: Vec<Value>,
        env: &Env<'_>,
        mut each: impl FnMut(Vec<Value>) -> Result<ControlFlow<()>, Error>,
    ) -> Fails<()> {
        note::run();
        debug_assert!(subquery.bound.is_none(), "a subquery run while bound");
        let env = Env {
            collations: env.collations,
            outer: &outer,
            subqueries: self,
        };
        let done = match &subquery.node {
            Node::Union(compound) => {
                union::rows(self.tx, compound, &env, self.limits, &mut each).map_err(Box::new)
            }
            node => query_each(self.tx, node, &env, self.limits, each).map_err(Box::new),
        };
        if done.is_err() {
            self.failed();
        }
        done
    }

    /// A subquery gave an error, and so nothing of it is kept. The error may be caught, a held
    /// table's key's or a lookup's value set aside (`Loops::probe`, `index::known_values`), and
    /// the subquery then run again, and every subquery in `FROM` inside it, those that ended
    /// among them: they may be asked for again.
    fn failed(&self) {
        if cfg!(debug_assertions) {
            self.ended.borrow_mut().clear();
        }
    }

    /// Whether `derived`, read first by its block, hands its rows on as they are made: its rows
    /// are not kept already (a fallback of a join read in order can start from one its first
    /// attempt held), its block runs once, and fewer than [`OPEN`] are open.
    fn hands_on(&self, derived: &Derived) -> bool {
        #[cfg(not(test))]
        let most = OPEN;
        #[cfg(test)]
        let most = open::most();
        derived.once
            && self.open.get() < most
            && !matches!(self.kept.borrow().get(&derived.id), Some(Kept::Rows(_)))
    }

    /// One run of `derived`, its rows given to `each`, which can stop them. Not inlined: a frame
    /// under every level of subqueries in `FROM`, which holds no slot of what is kept.
    #[inline(never)]
    fn handed_on(&self, derived: &Derived, each: &mut Each<'_>) -> Result<(), Error> {
        note::run();
        debug_assert!(
            derived.bound.is_none(),
            "a subquery in FROM run while bound"
        );
        debug_assert!(
            !self.ended.borrow().contains(&derived.id),
            "a subquery in FROM made twice"
        );
        // It sees nothing outside itself: no captured values.
        let env = self.env();
        note::hand_on();
        self.open.set(self.open.get() + 1);
        let done = match &derived.node {
            Node::Union(compound) => union::rows(self.tx, compound, &env, self.limits, each),
            node => query_each(self.tx, node, &env, self.limits, each),
        };
        self.open.set(self.open.get() - 1);
        match done.is_err() {
            true => self.failed(),
            false if cfg!(debug_assertions) => {
                self.ended.borrow_mut().insert(derived.id);
            }
            false => {}
        }
        done
    }
}

impl<C: Connector> Runner<'_, C> {
    /// The edges of `subquery`, an uncorrelated quantified comparison's, `read` from an index
    /// (`docs/sql-new-reads-plan.md`, section 9): whether its range has an entry, whether its
    /// NULL point has one where it admits NULLs, and its first and last entries past the NULLs,
    /// each row read by its id. Not inlined.
    #[inline(never)]
    fn edges_read(&self, subquery: &Subquery, read: &EdgesRead) -> Result<Edges, Error> {
        use std::ops::Bound::Included;
        let Node::Query {
            source: Source::Table(table, _),
            ..
        } = &subquery.node
        else {
            unreachable!("edges read of a table");
        };
        let (tx, index) = (self.tx, read.index.as_str());
        let first = |range: &crate::sql::plan::Range, last: bool| -> Result<Option<u64>, Error> {
            let (from, to) = super::bounds(range);
            let id = match last {
                false => tx.index_range(table, index, from, to)?.next(),
                true => tx.index_range_rev(table, index, from, to)?.next(),
            };
            Ok(id.transpose()?)
        };
        if first(&read.all, false)?.is_none() {
            return Ok(Edges::of(false, false, None));
        }
        let null = match read.nulls {
            true => {
                let key: Vec<Value> = (read.prefix.iter().cloned()).chain([Value::Null]).collect();
                let mut ids = tx.index_range(table, index, Included(&key), Included(&key))?;
                ids.next().transpose()?.is_some()
            }
            false => false,
        };
        let value = |id: u64| -> Result<Value, Error> {
            Ok(super::get(tx, table, id)?.swap_remove(read.column))
        };
        let ends = match (first(&read.values, false)?, first(&read.values, true)?) {
            (Some(least), Some(greatest)) => Some((value(least)?, value(greatest)?)),
            _ => None,
        };
        Ok(Edges::of(true, null, ends))
    }
}

impl<C: Connector> Subqueries for Runner<'_, C> {
    fn stopped(&self) -> bool {
        (self.stop.as_ref()).is_some_and(|flag| flag.reason().is_some())
    }

    fn memory(&self) -> Option<&Memory<'_>> {
        self.memory.as_ref()
    }

    fn row(&self, subquery: &Subquery, row: &[Value], env: &Env<'_>) -> Fails<Rc<Vec<Value>>> {
        let correlated = subquery.is_correlated();
        if !correlated && let Some(Kept::Row(values)) = self.kept(subquery.id) {
            return Ok(values);
        }
        let outer = self.captured(subquery, row, env)?;
        if correlated
            && let Some((captured, values)) = self.last.borrow().get(&subquery.id)
            && *captured == outer
        {
            return Ok(values.clone());
        }
        let keep = correlated.then(|| outer.clone());
        let mut first = None;
        let mut rows = 0;
        self.run_captured(subquery, outer, env, |result| {
            rows += 1;
            if rows > 1 {
                return Ok(ControlFlow::Break(()));
            }
            first = Some(result);
            Ok(ControlFlow::Continue(()))
        })?;
        if rows > 1 {
            self.failed();
            return Err(Box::new(Error::Evaluation {
                what: "a subquery of more than one row where a row value stands",
                span: subquery.span,
            }));
        }
        let width = subquery.node.output().len();
        let values = Rc::new(first.unwrap_or_else(|| vec![Value::Null; width]));
        match keep {
            Some(captured) => {
                (self.last.borrow_mut()).insert(subquery.id, (captured, values.clone()));
            }
            None => self.keep(subquery.id, Kept::Row(values.clone())),
        }
        Ok(values)
    }

    fn row_set(
        &self,
        subquery: &Subquery,
        by: &[By],
        row: &[Value],
        env: &Env<'_>,
    ) -> Fails<Rc<RowSet>> {
        if let Some(Kept::RowSet(set)) = self.kept(subquery.id) {
            return Ok(set);
        }
        let mut rows = Vec::new();
        let mut gathered = Charge::new(env);
        self.run(subquery, row, env, |result| {
            gathered.take_row(&result);
            rows.push(result);
            Ok(ControlFlow::Continue(()))
        })?;
        let set = Rc::new(RowSet::of(rows, by, env.collations));
        drop(gathered);
        self.keep(subquery.id, Kept::RowSet(set.clone()));
        Ok(set)
    }

    fn contains_row(
        &self,
        subquery: &Subquery,
        x: &[Value],
        by: &[By],
        span: Span,
        row: &[Value],
        env: &Env<'_>,
    ) -> Fails<Option<bool>> {
        if !subquery.is_correlated() {
            let set = self.row_set(subquery, by, row, env)?;
            return set.contains(x, by, span, env.collations);
        }
        // Correlated: until a row equals `x`, remembering whether a comparison was NULL.
        let (mut any, mut null, mut found) = (false, false, false);
        self.run(subquery, row, env, |result| {
            any = true;
            match compare_rows(CompareOp::Eq, x, &result, by, span, env.collations)
                .map_err(|e| *e)?
            {
                Some(true) => {
                    found = true;
                    Ok(ControlFlow::Break(()))
                }
                Some(false) => Ok(ControlFlow::Continue(())),
                None => {
                    null = true;
                    Ok(ControlFlow::Continue(()))
                }
            }
        })?;
        Ok(match (any, found) {
            (false, _) => Some(false),
            (true, true) => Some(true),
            (true, false) if null => None,
            (true, false) => Some(false),
        })
    }

    fn quantified_row(
        &self,
        subquery: &Subquery,
        x: &[Value],
        how: &RowHow<'_>,
        span: Span,
        row: &[Value],
        env: &Env<'_>,
    ) -> Fails<Option<bool>> {
        if !subquery.is_correlated() {
            let set = self.row_set(subquery, how.by, row, env)?;
            return set.answer(x, how, span, env.collations);
        }
        // Correlated: until a row decides it.
        let (mut any, mut null, mut decided) = (false, false, false);
        self.run(subquery, row, env, |result| {
            any = true;
            match how
                .decides(x, &result, span, env.collations)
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
            (true, false) => how.undecided(null),
        })
    }

    fn derived(&self, derived: &Derived) -> Result<Rc<Vec<Vec<Value>>>, Error> {
        if let Some(Kept::Rows(rows)) = self.kept(derived.id) {
            return Ok(rows);
        }
        note::run();
        debug_assert!(
            derived.bound.is_none(),
            "a subquery in FROM run while bound"
        );
        debug_assert!(
            !self.ended.borrow().contains(&derived.id),
            "a subquery in FROM made twice"
        );
        // It sees nothing outside itself: no captured values.
        let env = self.env();
        let mut rows = Vec::new();
        let mut gathered = Charge::new(&env);
        query_each(self.tx, &derived.node, &env, self.limits, |row| {
            gathered.take_row(&row);
            rows.push(row);
            Ok(ControlFlow::Continue(()))
        })
        .inspect_err(|_| self.failed())?;
        drop(gathered);
        let rows = Rc::new(rows);
        self.keep(derived.id, Kept::Rows(rows.clone()));
        Ok(rows)
    }

    fn derived_each(&self, derived: &Derived, each: &mut Each<'_>) -> Result<(), Error> {
        if self.hands_on(derived) {
            return self.handed_on(derived, each);
        }
        let rows = self.derived(derived)?;
        for row in rows.iter() {
            if each(row.clone())?.is_break() {
                break;
            }
        }
        Ok(())
    }

    fn set(&self, subquery: &Subquery, by: &By, row: &[Value], env: &Env<'_>) -> Fails<Rc<Set>> {
        if let Some(Kept::Set(set)) = self.kept(subquery.id) {
            return Ok(set);
        }
        let mut values = Vec::new();
        let mut gathered = Charge::new(env);
        self.run(subquery, row, env, |mut result| {
            gathered.take_row(&result);
            values.push(result.pop().expect("an IN's subquery has one column"));
            Ok(ControlFlow::Continue(()))
        })?;
        let set = Rc::new(Set::of(values, by, env.collations));
        drop(gathered);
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
        if let Some(read) = &subquery.edges {
            let edges = Rc::new(self.edges_read(subquery, read).map_err(Box::new)?);
            self.keep(subquery.id, Kept::Edges(edges.clone()));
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
        // Correlated: kept by its captured values and `x`; else until a value decides
        // it, or for a NULL `x` the first row.
        let outer = self.captured(subquery, row, env)?;
        let key = key_of(&outer, Some(x));
        if let Some(key) = &key
            && let Some(Answer::Truth(answer)) = self.answered(subquery.id, key)
        {
            return Ok(answer);
        }
        let (mut any, mut null, mut decided) = (false, false, false);
        self.run_captured(subquery, outer, env, |mut result| {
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
        let answer = match (any, decided) {
            (false, _) => Some(how.all),
            (true, true) => Some(!how.all),
            (true, false) => how.undecided(x.is_null() || null),
        };
        if let Some(key) = key {
            self.keep_answer(subquery.id, key, Answer::Truth(answer));
        }
        Ok(answer)
    }

    fn scalar(&self, subquery: &Subquery, row: &[Value], env: &Env<'_>) -> Fails<Value> {
        let keep = !subquery.is_correlated();
        if keep && let Some(Kept::Scalar(value)) = self.kept(subquery.id) {
            return Ok(value);
        }
        let outer = self.captured(subquery, row, env)?;
        let key = (!keep).then(|| key_of(&outer, None));
        if let Some(Some(key)) = &key
            && let Some(Answer::Scalar(value)) = self.answered(subquery.id, key)
        {
            return Ok(value);
        }
        let mut first = None;
        let mut rows = 0;
        self.run_captured(subquery, outer, env, |mut result| {
            rows += 1;
            if rows > 1 {
                return Ok(ControlFlow::Break(()));
            }
            first = result.pop();
            Ok(ControlFlow::Continue(()))
        })?;
        if rows > 1 {
            self.failed();
            return Err(Box::new(Error::Evaluation {
                what: "a subquery of more than one row where a value stands",
                span: subquery.span,
            }));
        }
        let value = first.unwrap_or(Value::Null);
        match key {
            Some(Some(key)) => self.keep_answer(subquery.id, key, Answer::Scalar(value.clone())),
            Some(None) => {}
            None => self.keep(subquery.id, Kept::Scalar(value.clone())),
        }
        Ok(value)
    }

    fn exists(&self, subquery: &Subquery, row: &[Value], env: &Env<'_>) -> Fails<bool> {
        let keep = !subquery.is_correlated();
        if keep && let Some(Kept::Exists(found)) = self.kept(subquery.id) {
            return Ok(found);
        }
        let outer = self.captured(subquery, row, env)?;
        let key = (!keep).then(|| key_of(&outer, None));
        if let Some(Some(key)) = &key
            && let Some(Answer::Exists(found)) = self.answered(subquery.id, key)
        {
            return Ok(found);
        }
        let mut found = false;
        self.run_captured(subquery, outer, env, |_| {
            found = true;
            Ok(ControlFlow::Break(()))
        })?;
        match key {
            Some(Some(key)) => self.keep_answer(subquery.id, key, Answer::Exists(found)),
            Some(None) => {}
            None => self.keep(subquery.id, Kept::Exists(found)),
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
        // Correlated: kept by its captured values and `x`; else until a value equals `x`,
        // or for a NULL `x` the first row.
        let outer = self.captured(subquery, row, env)?;
        let key = key_of(&outer, Some(x));
        if let Some(key) = &key
            && let Some(Answer::Truth(answer)) = self.answered(subquery.id, key)
        {
            return Ok(answer);
        }
        let (mut any, mut null, mut found) = (false, false, false);
        self.run_captured(subquery, outer, env, |mut result| {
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
        let answer = match (any, found) {
            (false, _) => Some(false),
            (true, true) => Some(true),
            (true, false) if x.is_null() || null => None,
            (true, false) => Some(false),
        };
        if let Some(key) = key {
            self.keep_answer(subquery.id, key, Answer::Truth(answer));
        }
        Ok(answer)
    }
}

/// A thread's number for the tests in place of [`OPEN`]: with 0 every subquery in `FROM` is
/// run and its rows kept, as before `docs/sql-from-rows-plan.md`.
#[cfg(test)]
pub(in crate::sql) mod open {
    use std::cell::Cell;

    thread_local! {
        static MOST: Cell<usize> = const { Cell::new(super::OPEN) };
    }

    /// The most open at a time on this thread.
    pub(in crate::sql) fn most() -> usize {
        MOST.with(Cell::get)
    }

    /// Sets the most on this thread, giving what it was.
    pub(in crate::sql) fn set(most: usize) -> usize {
        MOST.with(|c| c.replace(most))
    }
}
