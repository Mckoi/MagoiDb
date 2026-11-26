//! Random statements with subqueries against a reference written apart
//! (`docs/sql-subqueries-plan.md`, sections 13 and 17, `sub_oracle`), on `oracle`'s twins:
//! `ix` with indexes and `sc` with none, of `model`'s columns and rows.
//!
//! A statement holds one to three subqueries, of each form, uncorrelated and correlated,
//! nested to three, in a select item, a `WHERE` and an `ON`; their own `WHERE`s are
//! `oracle`'s usable conjuncts, comparisons with a captured value or with a scalar
//! subquery, sets, and `model`'s random BOOLEANs. A share has a subquery in `FROM` as the
//! statement's source, a share joins the source to itself with the subqueries in the
//! `ON`, and a share is a write.
//!
//! **The reference** runs every query over the rows in memory by plain loops, its
//! expressions by `model`'s evaluator: a subquery when an expression's evaluation reaches
//! it, an uncorrelated one once and its result kept, a scalar of more than one row an
//! error at the subquery, the `AND` of a `WHERE` stopping at its first FALSE.
//!
//! 1. **Every query scanned and held** (`Reads::Held`, on `sc`) gives exactly what the
//!    reference gives: the rows in their order, or the error at its span.
//! 2. **The plan chosen** (on `ix`), at three factors and two budgets, gives the same
//!    rows wherever the first runs; but where it fails inside a subquery that makes a
//!    range and the first never ran it, which is counted and must happen
//!    (assumption 6).
//! 3. **Each correlated subquery of a select item**, run again as a statement with its
//!    captured values written in as constants for each row of a statement that ran,
//!    gives the same value.
//!
//! The first and the third hold a statement's result, which a rewrite of subqueries into
//! joins must leave as it is; the second's count of the exception holds this plan's way.

use std::collections::HashMap;

use super::model::{self, COLUMNS, E, Failure, Gen, K, e, truth, write};
use super::oracle::{conjunct, twins};
use super::support::{Sim, setup_tables};
use crate::model::tables::{Tx, Type, Value};
use crate::sql::plan::{Choices, LoopOrder, Reads};
use crate::sql::{self, Error, Params};
use crate::test_support::Rng;

/// What a scalar subquery gives of its rows.
#[derive(Debug, Clone)]
enum Item {
    /// A column, from the first row; with `LIMIT 1`, or else an error for a second.
    Column(usize, bool),
    Count,
    Max(usize),
    Min(usize),
}

#[derive(Debug, Clone)]
enum Form {
    Scalar(Item),
    Exists,
    /// `x [NOT] IN (SELECT c ...)`, `x` the current row's column `c`.
    In(usize, bool),
    /// `x op ANY (SELECT c ...)`, `SOME` or `ALL` as `word` says
    /// (`docs/sql-quantified-plan.md`), `x` the current row's column `x` and `c` the
    /// subquery's: the same column, or an INTEGER one against the REAL one.
    Quantified {
        x: usize,
        c: usize,
        op: &'static str,
        word: &'static str,
    },
}

impl Form {
    /// Whether it is a quantified comparison's `ALL`.
    fn all(&self) -> bool {
        matches!(self, Form::Quantified { word: "ALL", .. })
    }
}

/// A subquery: its number among the statement's, its alias, its form, its `WHERE`'s
/// conjuncts, how many queries out it reads beyond itself (0 for an uncorrelated one),
/// and its span once written.
#[derive(Debug, Clone)]
struct Sub {
    id: usize,
    alias: String,
    form: Form,
    filter: Vec<X>,
    reach: usize,
    span: (usize, usize),
}

/// An expression of a query's `WHERE` or select item, over the row of that query.
#[derive(Debug, Clone)]
enum X {
    /// `model`'s, its columns the current row's.
    Model(E),
    /// `c op (scalar)`, `c` the current row's column.
    Cmp(&'static str, usize, Box<Sub>),
    /// `c op outer.c`, the column of the row `level` queries out.
    Outer(&'static str, usize, usize),
    /// `EXISTS` or `IN`, `NOT` before it if set.
    Sub(Box<Sub>, bool),
    /// A scalar subquery as a select item.
    Item(Box<Sub>),
}

impl X {
    /// How many queries out it reads beyond the query it stands in.
    fn reach(&self) -> usize {
        match self {
            X::Model(_) => 0,
            X::Outer(_, _, level) => *level,
            X::Cmp(_, _, sub) | X::Sub(sub, _) | X::Item(sub) => sub.reach.saturating_sub(1),
        }
    }
}

/// The generator's state: the random stream, the next subquery's number, and the
/// aliases of the queries around the one generated, the statement's first.
struct G<'a> {
    g: Gen<'a>,
    next: usize,
    aliases: Vec<String>,
    /// How many more subqueries the statement may hold: one to three in all.
    left: usize,
}

impl G<'_> {
    fn column(&mut self) -> usize {
        self.g.rng.below(COLUMNS.len() as u64) as usize
    }

    /// A conjunct of a `WHERE` of the query at the top of `aliases`, `depth` the levels
    /// of subqueries it may still hold.
    fn conjunct(&mut self, depth: u32) -> X {
        let here = self.aliases.len();
        let roll = self.g.rng.below(13);
        // A statement holds three subqueries at most.
        let depth = if self.left == 0 { 0 } else { depth };
        match roll {
            0..=2 => X::Model(self.model_conjunct()),
            3 if here > 1 => {
                let c = self.column();
                let level = 1 + self.g.rng.below(here as u64 - 1) as usize;
                X::Outer(self.g.pick(&["=", "<", ">="]), c, level)
            }
            4..=5 if depth > 0 => {
                let c = self.column();
                let item = self.item(c);
                let sub = self.sub(Form::Scalar(item), depth - 1);
                X::Cmp(self.g.pick(&["=", "<", ">", "<>"]), c, Box::new(sub))
            }
            6..=7 if depth > 0 => {
                let c = self.column();
                let negated = self.g.rng.one_in(4);
                X::Sub(Box::new(self.sub(Form::In(c, negated), depth - 1)), false)
            }
            8 if depth > 0 => {
                let negated = self.g.rng.one_in(3);
                X::Sub(Box::new(self.sub(Form::Exists, depth - 1)), negated)
            }
            9..=10 if depth > 0 => {
                let negated = self.g.rng.one_in(5);
                let form = self.quantified();
                X::Sub(Box::new(self.sub(form, depth - 1)), negated)
            }
            _ => X::Model(self.model_conjunct()),
        }
    }

    /// `oracle`'s usable conjunct of a column, or one time in five `model`'s random
    /// BOOLEAN, which may fail.
    fn model_conjunct(&mut self) -> E {
        if self.g.rng.one_in(5) {
            self.g.of(Type::Boolean, 2)
        } else {
            let c = self.column();
            conjunct(&mut self.g, c)
        }
    }

    /// A quantified comparison's form: each operator, each spelling of the quantifier,
    /// a column against itself or an INTEGER one against the REAL one.
    fn quantified(&mut self) -> Form {
        let x = self.column();
        let c = match COLUMNS[x].1 {
            Type::Integer if self.g.rng.one_in(3) => 2,
            Type::Real if self.g.rng.one_in(3) => 1,
            _ => x,
        };
        let op = self.g.pick(&["=", "<>", "<", "<=", ">", ">="]);
        let word = self.g.pick(&["ANY", "SOME", "ALL", "ALL"]);
        Form::Quantified { x, c, op, word }
    }

    /// What a scalar subquery compared with column `c` gives: of `c`'s type.
    fn item(&mut self, c: usize) -> Item {
        let integer = COLUMNS[c].1 == Type::Integer;
        match self.g.rng.below(6) {
            0 if integer => Item::Count,
            1 => Item::Max(c),
            2 => Item::Min(c),
            3 => Item::Column(c, false),
            _ => Item::Column(c, true),
        }
    }

    /// A subquery of `form` of the query at the top of `aliases`.
    fn sub(&mut self, form: Form, depth: u32) -> Sub {
        self.left = self.left.saturating_sub(1);
        let id = self.next;
        self.next += 1;
        let alias = format!("s{id}");
        self.aliases.push(alias.clone());
        let n = self.g.rng.below(2) + u64::from(self.g.rng.one_in(4));
        let mut filter: Vec<X> = (0..n).map(|_| self.conjunct(depth)).collect();
        // One in two correlated with the query around it, in the column the form reads.
        let here = self.aliases.len();
        if self.g.rng.one_in(2) {
            let c = self.column();
            let level = 1 + self.g.rng.below(here as u64 - 1).min(1) as usize;
            filter.push(X::Outer("=", c, level));
        }
        self.aliases.pop();
        let reach = filter.iter().map(X::reach).max().unwrap_or(0);
        Sub {
            id,
            alias,
            form,
            filter,
            reach,
            span: (0, 0),
        }
    }
}

/// What a statement is: a query of a select item and a `WHERE` on the twin, its source,
/// or a write.
#[derive(Debug, Clone)]
enum Statement {
    Query {
        item: Option<X>,
        filter: Vec<X>,
        /// The source a subquery in `FROM` of the twin filtered by this.
        from: Option<E>,
        /// The `WHERE`'s conjuncts are the `ON` of a join of the twin to itself.
        on: bool,
    },
    Delete(Vec<X>),
    /// `UPDATE ... SET i = (scalar) WHERE ...`.
    Update(Box<Sub>, Vec<X>),
}

/// How the text is written: the twin's name, the aliases of the queries around, and
/// for check 3 the statement's row whose values stand for its columns.
struct Writer<'a> {
    table: &'a str,
    aliases: Vec<String>,
    constants: Option<&'a [Value]>,
}

impl Writer<'_> {
    /// The name the query `level` queries out goes by: a write's target by its name.
    fn alias(&self, level: usize) -> &str {
        match self.aliases[self.aliases.len() - 1 - level].as_str() {
            "" => self.table,
            alias => alias,
        }
    }

    /// A column of the query `level` queries out: its value written in, if it is the
    /// statement's and the writer has its row.
    fn column(&self, c: usize, level: usize) -> String {
        if let Some(row) = self.constants
            && self.aliases.len() - 1 - level == 0
        {
            return literal(&row[c]);
        }
        format!("{}.{}", self.alias(level), COLUMNS[c].0)
    }

    fn x(&mut self, x: &mut X, out: &mut String) {
        match x {
            X::Model(expr) => {
                // A write's own columns bare, so that the text does not name the twin.
                let prefix = match self.aliases.last().map(String::as_str) {
                    Some("") => String::new(),
                    _ => format!("{}.", self.alias(0)),
                };
                expr.qualify(&mut |c| (format!("{prefix}{}", COLUMNS[c].0), c));
                write(expr, out);
            }
            X::Cmp(op, c, sub) => {
                out.push('(');
                out.push_str(&self.column(*c, 0));
                out.push_str(&format!(" {op} "));
                self.sub(sub, out);
                out.push(')');
            }
            X::Outer(op, c, level) => {
                out.push_str(&format!(
                    "({} {op} {})",
                    self.column(*c, 0),
                    self.column(*c, *level)
                ));
            }
            X::Sub(sub, negated) => {
                if *negated {
                    out.push_str("(NOT ");
                }
                self.sub(sub, out);
                if *negated {
                    out.push(')');
                }
            }
            X::Item(sub) => self.sub(sub, out),
        }
    }

    fn conjuncts(&mut self, list: &mut [X], out: &mut String) {
        for (i, x) in list.iter_mut().enumerate() {
            if i > 0 {
                out.push_str(" AND ");
            }
            self.x(x, out);
        }
    }

    fn sub(&mut self, sub: &mut Sub, out: &mut String) {
        let start = out.len();
        let outer_column = |w: &Self, c: usize| w.column(c, 0);
        if let Form::In(c, negated) = sub.form {
            out.push_str(&outer_column(self, c));
            out.push_str(if negated { " NOT IN " } else { " IN " });
        }
        if let Form::Quantified { x, op, word, .. } = sub.form {
            out.push_str(&outer_column(self, x));
            out.push_str(&format!(" {op} {word} "));
        }
        let at = out.len();
        if matches!(sub.form, Form::Exists) {
            out.push_str("EXISTS ");
        }
        self.aliases.push(sub.alias.clone());
        let a = sub.alias.clone();
        let item = match &sub.form {
            Form::Scalar(Item::Column(c, _)) | Form::In(c, _) | Form::Quantified { c, .. } => {
                format!("{a}.{}", COLUMNS[*c].0)
            }
            Form::Scalar(Item::Count) => "count(*)".into(),
            Form::Scalar(Item::Max(c)) => format!("max({a}.{})", COLUMNS[*c].0),
            Form::Scalar(Item::Min(c)) => format!("min({a}.{})", COLUMNS[*c].0),
            Form::Exists => "1".into(),
        };
        out.push_str(&format!("(SELECT {item} FROM {} {a}", self.table));
        if !sub.filter.is_empty() {
            out.push_str(" WHERE ");
            self.conjuncts(&mut sub.filter, out);
        }
        if let Form::Scalar(Item::Column(_, true)) = sub.form {
            out.push_str(" LIMIT 1");
        }
        out.push(')');
        self.aliases.pop();
        // A scalar's and an `EXISTS`'s span is its own; an `IN`'s the whole form's.
        sub.span = match sub.form {
            Form::In(..) | Form::Quantified { .. } => (start, out.len()),
            _ => (at, out.len()),
        };
    }
}

/// A value as a literal of the text.
fn literal(v: &Value) -> String {
    let mut x = e(K::Lit(v.clone()));
    let mut out = String::new();
    write(&mut x, &mut out);
    out
}

/// Writes `statement` on the twin `table`.
fn text_of(statement: &mut Statement, table: &str) -> String {
    let mut w = Writer {
        table,
        aliases: vec!["m".into()],
        constants: None,
    };
    let mut out = String::new();
    match statement {
        Statement::Query {
            item,
            filter,
            from,
            on,
        } => {
            out.push_str("SELECT m.id");
            if let Some(item) = item {
                out.push_str(", ");
                w.x(item, &mut out);
            }
            match from {
                Some(conjunct) => {
                    out.push_str(&format!(" FROM (SELECT * FROM {table} WHERE "));
                    write(conjunct, &mut out);
                    out.push_str(") m");
                }
                None => out.push_str(&format!(" FROM {table} m")),
            }
            if *on {
                // The join's own table goes by `m` in its `ON`, as the source does in a
                // `WHERE`: the source is `p` here.
                out.clear();
                out.push_str("SELECT m.id");
                if let Some(item) = item {
                    out.push_str(", ");
                    w.x(item, &mut out);
                }
                out.push_str(&format!(" FROM {table} p JOIN {table} m ON m.id = p.id"));
                if !filter.is_empty() {
                    out.push_str(" AND ");
                    w.conjuncts(filter, &mut out);
                }
            } else if !filter.is_empty() {
                out.push_str(" WHERE ");
                w.conjuncts(filter, &mut out);
            }
        }
        Statement::Delete(filter) => {
            out.push_str(&format!("DELETE FROM {table}"));
            w.aliases = vec![String::new()];
            if !filter.is_empty() {
                out.push_str(" WHERE ");
                w.conjuncts(filter, &mut out);
            }
        }
        Statement::Update(value, filter) => {
            out.push_str(&format!("UPDATE {table} SET i = "));
            w.aliases = vec![String::new()];
            w.sub(value, &mut out);
            if !filter.is_empty() {
                out.push_str(" WHERE ");
                w.conjuncts(filter, &mut out);
            }
        }
    }
    out
}

/// Writes the scalar subquery `sub` of a select item as a statement of its own on `sc`,
/// the statement's row `row` written in for its columns.
fn constant_text(sub: &Sub, row: &[Value]) -> String {
    let mut w = Writer {
        table: "sc",
        aliases: vec!["m".into()],
        constants: Some(row),
    };
    let mut sub = sub.clone();
    let mut out = String::from("SELECT ");
    w.sub(&mut sub, &mut out);
    out.push_str(" FROM sc m WHERE m.id = 0");
    out
}

// The reference.

type R = Result<Value, Failure>;

/// What an uncorrelated subquery gave, kept.
#[derive(Clone)]
enum Kept {
    Value(Value),
    Values(Vec<Value>),
    Exists(bool),
}

struct Reference<'a> {
    rows: &'a [Vec<Value>],
    kept: HashMap<usize, Kept>,
}

/// Compares `a` and `b`, values of column `c`, by `op` as the layer does: by its
/// collation, through `model`'s evaluator.
fn compare(op: &'static str, c: usize, a: &Value, b: &Value) -> Option<bool> {
    let left = match COLUMNS[c].2 {
        Some(collation) => e(K::Collate(Box::new(e(K::Lit(a.clone()))), collation)),
        None => e(K::Lit(a.clone())),
    };
    let x = e(K::Cmp(op, Box::new(left), Box::new(e(K::Lit(b.clone())))));
    truth(&model::eval(&x, &[]).expect("a comparison does not fail"))
}

impl Reference<'_> {
    /// The `AND` of `list` for the rows `stack`, the current one last: FALSE at the
    /// first FALSE, else NULL if one is NULL, else TRUE.
    fn all(&mut self, list: &[X], stack: &[&[Value]]) -> Result<Option<bool>, Failure> {
        let mut null = false;
        for x in list {
            match truth(&self.x(x, stack)?) {
                Some(false) => return Ok(Some(false)),
                Some(true) => {}
                None => null = true,
            }
        }
        Ok(if null { None } else { Some(true) })
    }

    fn x(&mut self, x: &X, stack: &[&[Value]]) -> R {
        let row = *stack.last().unwrap();
        Ok(match x {
            X::Model(expr) => model::eval(expr, row)?,
            X::Outer(op, c, level) => {
                let outer = stack[stack.len() - 1 - level];
                Value::from_truth(compare(op, *c, &row[*c], &outer[*c]))
            }
            X::Cmp(op, c, sub) => {
                let value = self.scalar(sub, stack)?;
                Value::from_truth(compare(op, *c, &row[*c], &value))
            }
            X::Sub(sub, negated) => {
                let value = match sub.form {
                    Form::Exists => Some(self.exists(sub, stack)?),
                    Form::In(c, not) => self.contains(sub, c, &row[c], stack)?.map(|b| b != not),
                    Form::Quantified { x, .. } => self.quantified(sub, &row[x], stack)?,
                    Form::Scalar(_) => unreachable!("a scalar is compared"),
                };
                Value::from_truth(value.map(|b| b != *negated))
            }
            X::Item(sub) => match sub.form {
                Form::Quantified { x, .. } => {
                    Value::from_truth(self.quantified(sub, &row[x], stack)?)
                }
                _ => self.scalar(sub, stack)?,
            },
        })
    }

    /// The rows of the twin `sub` keeps, each given to `each` until it answers `false`.
    fn run(
        &mut self,
        sub: &Sub,
        stack: &[&[Value]],
        mut each: impl FnMut(&[Value]) -> Result<bool, Failure>,
    ) -> Result<(), Failure> {
        let rows = self.rows;
        for row in rows {
            let mut inner = stack.to_vec();
            inner.push(row);
            if self.all(&sub.filter, &inner)? == Some(true) && !each(row)? {
                break;
            }
        }
        Ok(())
    }

    fn scalar(&mut self, sub: &Sub, stack: &[&[Value]]) -> R {
        if sub.reach == 0
            && let Some(Kept::Value(v)) = self.kept.get(&sub.id)
        {
            return Ok(v.clone());
        }
        let Form::Scalar(item) = &sub.form else {
            unreachable!("a scalar's form");
        };
        let mut values = Vec::new();
        let mut count = 0i64;
        let item = item.clone();
        let mut two = false;
        self.run(sub, stack, |row| {
            count += 1;
            match &item {
                Item::Column(c, limit1) => {
                    if values.len() == 1 {
                        two = !limit1;
                        return Ok(false);
                    }
                    values.push(row[*c].clone());
                    Ok(!limit1)
                }
                Item::Max(c) | Item::Min(c) => {
                    values.push(row[*c].clone());
                    Ok(true)
                }
                Item::Count => Ok(true),
            }
        })?;
        if two {
            return Err((
                "a subquery of more than one row where a value stands",
                sub.span,
            ));
        }
        let value = match item {
            Item::Column(..) => values.pop().unwrap_or(Value::Null),
            Item::Count => Value::Integer(count),
            Item::Max(c) | Item::Min(c) => {
                let op = if matches!(item, Item::Max(_)) {
                    ">"
                } else {
                    "<"
                };
                let mut best: Option<Value> = None;
                for v in values.into_iter().filter(|v| !v.is_null()) {
                    if best
                        .as_ref()
                        .is_none_or(|b| compare(op, c, &v, b) == Some(true))
                    {
                        best = Some(v);
                    }
                }
                best.unwrap_or(Value::Null)
            }
        };
        if sub.reach == 0 {
            self.kept.insert(sub.id, Kept::Value(value.clone()));
        }
        Ok(value)
    }

    fn exists(&mut self, sub: &Sub, stack: &[&[Value]]) -> Result<bool, Failure> {
        if sub.reach == 0
            && let Some(Kept::Exists(b)) = self.kept.get(&sub.id)
        {
            return Ok(*b);
        }
        let mut found = false;
        self.run(sub, stack, |_| {
            found = true;
            Ok(false)
        })?;
        if sub.reach == 0 {
            self.kept.insert(sub.id, Kept::Exists(found));
        }
        Ok(found)
    }

    /// `x IN (sub)`, the subquery's column `c`.
    fn contains(
        &mut self,
        sub: &Sub,
        c: usize,
        x: &Value,
        stack: &[&[Value]],
    ) -> Result<Option<bool>, Failure> {
        let values = if sub.reach == 0 {
            match self.kept.get(&sub.id) {
                Some(Kept::Values(values)) => values.clone(),
                _ => {
                    let mut values = Vec::new();
                    self.run(sub, stack, |row| {
                        values.push(row[c].clone());
                        Ok(true)
                    })?;
                    self.kept.insert(sub.id, Kept::Values(values.clone()));
                    values
                }
            }
        } else {
            // Until a value equals `x`, or for a NULL `x` the first row.
            let mut values = Vec::new();
            self.run(sub, stack, |row| {
                let v = row[c].clone();
                let stop = x.is_null() || compare("=", c, x, &v) == Some(true);
                values.push(v);
                Ok(!stop)
            })?;
            values
        };
        if values.is_empty() {
            return Ok(Some(false));
        }
        if x.is_null() {
            return Ok(None);
        }
        let mut null = false;
        for v in &values {
            match compare("=", c, x, v) {
                Some(true) => return Ok(Some(true)),
                Some(false) => {}
                None => null = true,
            }
        }
        Ok(if null { None } else { Some(false) })
    }
}

thread_local! {
    /// What the reference met of quantified comparisons: one evaluated, over no rows,
    /// of a NULL operand over a row or more, over a NULL value that left it undecided,
    /// decided by a value.
    static MET: std::cell::Cell<[usize; 5]> = const { std::cell::Cell::new([0; 5]) };
}

/// Counts one of [`MET`]'s cases.
fn met(i: usize) {
    MET.with(|m| {
        let mut counts = m.get();
        counts[i] += 1;
        m.set(counts);
    });
}

impl Reference<'_> {
    /// `x op ANY (sub)` or `x op ALL (sub)`, by section 4's first table, folded over every
    /// value, three-valued, knowing nothing of edges: an uncorrelated one's values read
    /// whole and kept; a correlated one read until a value decides it, or the first row
    /// for a NULL `x`, as the layer reads it.
    fn quantified(
        &mut self,
        sub: &Sub,
        x: &Value,
        stack: &[&[Value]],
    ) -> Result<Option<bool>, Failure> {
        let Form::Quantified { x: xc, c, op, .. } = sub.form else {
            unreachable!("a quantified comparison's form");
        };
        let all = sub.form.all();
        // `x op v` decides `ANY` where TRUE and `ALL` where FALSE.
        let decides = |v: &Value| compare(op, xc, x, v).map(|b| b != all);
        met(0);
        let values = if sub.reach == 0 {
            match self.kept.get(&sub.id) {
                Some(Kept::Values(values)) => values.clone(),
                _ => {
                    let mut values = Vec::new();
                    self.run(sub, stack, |row| {
                        values.push(row[c].clone());
                        Ok(true)
                    })?;
                    self.kept.insert(sub.id, Kept::Values(values.clone()));
                    values
                }
            }
        } else {
            let mut values = Vec::new();
            self.run(sub, stack, |row| {
                let v = row[c].clone();
                let stop = x.is_null() || decides(&v) == Some(true);
                values.push(v);
                Ok(!stop)
            })?;
            values
        };
        if values.is_empty() {
            met(1);
            return Ok(Some(all));
        }
        if x.is_null() {
            met(2);
            return Ok(None);
        }
        let mut null = false;
        for v in &values {
            match decides(v) {
                Some(true) => {
                    met(4);
                    return Ok(Some(!all));
                }
                Some(false) => {}
                None => null = true,
            }
        }
        if null {
            met(3);
            return Ok(None);
        }
        Ok(Some(all))
    }
}

trait FromTruth {
    fn from_truth(t: Option<bool>) -> Value;
}

impl FromTruth for Value {
    fn from_truth(t: Option<bool>) -> Value {
        t.map_or(Value::Null, Value::Boolean)
    }
}

/// Whether `x`, a conjunct of the statement's query, reads its row: one that reads none
/// is placed at the first table of a join's loops (`docs/sql-joins-plan.md`, section 5).
fn reads_row(x: &X) -> bool {
    match x {
        X::Model(expr) => !expr.fields().is_empty(),
        X::Sub(sub, _) => {
            matches!(sub.form, Form::In(..) | Form::Quantified { .. }) || sub.reach > 0
        }
        X::Cmp(..) | X::Outer(..) | X::Item(_) => true,
    }
}

/// What the reference gives for a query: its rows in id order, `m.id` and the item.
/// For a join of the twin to itself in the order written, `p` and then `m` held
/// (`joined`): the conjuncts that read no row first, at `p`, then every row of `m`
/// filtered as it is held, then the items for the rows kept.
fn reference_query(
    rows: &[Vec<Value>],
    item: Option<&X>,
    filter: &[X],
    from: Option<&E>,
    joined: bool,
) -> Result<Vec<Vec<Value>>, Failure> {
    let mut r = Reference {
        rows,
        kept: HashMap::new(),
    };
    let mut source = Vec::new();
    for row in rows {
        match from {
            Some(conjunct) => {
                if truth(&model::eval(conjunct, row)?) == Some(true) {
                    source.push(row);
                }
            }
            None => source.push(row),
        }
    }
    let mut out = Vec::new();
    if joined {
        let (first, held): (Vec<X>, Vec<X>) = filter.iter().cloned().partition(|x| !reads_row(x));
        let any: [&[Value]; 1] = [&rows[0]];
        if r.all(&first, &any)? != Some(true) {
            return Ok(out);
        }
        let mut kept = Vec::new();
        for row in source {
            let stack: [&[Value]; 1] = [row];
            if r.all(&held, &stack)? == Some(true) {
                kept.push(row);
            }
        }
        for row in kept {
            let stack: [&[Value]; 1] = [row];
            let mut made = vec![row[0].clone()];
            if let Some(item) = item {
                made.push(r.x(item, &stack)?);
            }
            out.push(made);
        }
        return Ok(out);
    }
    for row in source {
        let stack: [&[Value]; 1] = [row];
        if r.all(filter, &stack)? != Some(true) {
            continue;
        }
        let mut made = vec![row[0].clone()];
        if let Some(item) = item {
            made.push(r.x(item, &stack)?);
        }
        out.push(made);
    }
    Ok(out)
}

/// What the reference leaves of the twin after a write: every row gathered and every
/// value evaluated against the rows as found, then applied.
fn reference_write(rows: &[Vec<Value>], statement: &Statement) -> Result<Vec<Vec<Value>>, Failure> {
    let mut r = Reference {
        rows,
        kept: HashMap::new(),
    };
    let (filter, value) = match statement {
        Statement::Delete(filter) => (filter, None),
        Statement::Update(value, filter) => (filter, Some(value)),
        Statement::Query { .. } => unreachable!("a write"),
    };
    let mut after = Vec::new();
    for row in rows {
        let stack: [&[Value]; 1] = [row];
        let taken = r.all(filter, &stack)? == Some(true);
        match (taken, value) {
            (false, _) => after.push(row.clone()),
            (true, None) => {}
            (true, Some(value)) => {
                let mut row = row.clone();
                row[1] = r.scalar(value, &stack)?;
                after.push(row);
            }
        }
    }
    Ok(after)
}

/// What the layer gives: its rows, or an evaluation error's `what` and span. Any other
/// error fails the test.
fn layer(
    tx: &mut Tx<Sim>,
    text: &str,
    choices: &Choices,
    factor: u64,
    budget: u64,
) -> Result<Vec<Vec<Value>>, Failure> {
    let prepared = sql::prepare(text).unwrap_or_else(|err| panic!("{text}: {err}"));
    let plan = match sql::create_plan_with(tx, &prepared, &Params::new(), choices) {
        Ok(plan) => plan,
        Err(err) => panic!("{text}: {err:?}"),
    };
    match sql::exec::run_held(tx, plan, factor, budget) {
        Ok(result) => Ok(result.rows().to_vec()),
        Err(Error::Evaluation { what, span }) => Err((what, (span.start, span.end))),
        Err(err) => panic!("{text}: {err:?}"),
    }
}

/// The rows of the twin `table`, in row id order.
fn table_rows(tx: &mut Tx<Sim>, table: &str) -> Vec<Vec<Value>> {
    super::support::query(tx, &format!("SELECT * FROM {table}"))
}

/// The spans of the subqueries whose values a read's ranges can be made from: those of
/// a `WHERE`'s conjuncts, a scalar compared with a column, or a set.
fn range_spans(list: &[X], out: &mut Vec<(usize, usize)>) {
    for x in list {
        match x {
            X::Cmp(_, _, sub) | X::Sub(sub, false) => {
                out.push(sub.span);
                range_spans(&sub.filter, out);
            }
            X::Sub(sub, true) => range_spans(&sub.filter, out),
            _ => {}
        }
    }
}

#[test]
fn random_statements_against_a_reference() {
    let (_c, _magoi, db) = setup_tables("sql_sub_oracle");
    let seed = std::env::var("SUB_ORACLE_SEED")
        .ok()
        .and_then(|n| n.parse().ok());
    let mut rng = Rng::new(seed.unwrap_or(20_261_126));
    let rows = model::rows(&mut rng, 24);
    let mut tx = db.begin().unwrap();
    twins(&mut tx, &rows);
    tx.commit().unwrap();
    // A join's loops in the order written for both checks: the promise is of one order.
    let choices = |reads: Reads, written: bool| Choices {
        order: if written {
            LoopOrder::Written
        } else {
            LoopOrder::Chosen
        },
        reads,
        lengths: None,
    };
    let (mut ran, mut failed, mut exceptions, mut checked_constants) = (0, 0, 0, 0);
    let mut kinds = [0usize; 4];
    let count: usize = std::env::var("SUB_ORACLE_N")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(250);
    for n in 0..count {
        let mut g = G {
            g: Gen { rng: &mut rng },
            next: 0,
            aliases: vec!["m".into()],
            left: 0,
        };
        g.left = 1 + g.g.rng.below(3) as usize;
        let shape = g.g.rng.below(10);
        let mut statement = match shape {
            // Planted, one in twenty: a scalar subquery of every row makes a range of an
            // index the plan reads, behind a conjunct no row passes, so that the scan
            // never runs it (assumption 6's exception).
            _ if n % 20 == 0 => {
                let c = g.g.pick(&[1, 3, 4]);
                let sub = Sub {
                    id: 0,
                    alias: "s0".into(),
                    form: Form::Scalar(Item::Column(c, false)),
                    filter: Vec::new(),
                    reach: 0,
                    span: (0, 0),
                };
                let never = e(K::Cmp(
                    "<",
                    Box::new(e(K::Col(0))),
                    Box::new(e(K::Lit(Value::Integer(-1)))),
                ));
                Statement::Query {
                    item: None,
                    filter: vec![X::Model(never), X::Cmp("=", c, Box::new(sub))],
                    from: None,
                    on: false,
                }
            }
            0 => Statement::Delete((0..1 + g.g.rng.below(2)).map(|_| g.conjunct(2)).collect()),
            1 => {
                let item = g.item(1);
                let value = g.sub(Form::Scalar(item), 1);
                let filter = (0..g.g.rng.below(2)).map(|_| g.conjunct(1)).collect();
                Statement::Update(Box::new(value), filter)
            }
            _ => {
                let item = g.g.rng.one_in(2).then(|| {
                    if g.g.rng.one_in(3) {
                        let form = g.quantified();
                        return X::Item(Box::new(g.sub(form, 2)));
                    }
                    let c = g.column();
                    let item = g.item(c);
                    X::Item(Box::new(g.sub(Form::Scalar(item), 2)))
                });
                // A join's subqueries run for each pair of rows: two deep at most.
                let depth = if shape == 3 { 2 } else { 3 };
                let filter = (0..1 + g.g.rng.below(3))
                    .map(|_| g.conjunct(depth))
                    .collect();
                let from = (shape == 2).then(|| {
                    let c = g.column();
                    conjunct(&mut g.g, c)
                });
                Statement::Query {
                    item,
                    filter,
                    from,
                    on: shape == 3,
                }
            }
        };
        kinds[match &statement {
            Statement::Query { from: Some(_), .. } => 1,
            Statement::Query { on: true, .. } => 2,
            Statement::Query { .. } => 0,
            _ => 3,
        }] += 1;
        let scanned = text_of(&mut statement, "sc");
        let indexed = text_of(&mut statement, "ix");
        let want = match &statement {
            Statement::Query {
                item,
                filter,
                from,
                on,
            } => reference_query(&rows, item.as_ref(), filter, from.as_ref(), *on),
            write => reference_write(&rows, write),
        };
        // Check 1: every query scanned and held.
        let joined = matches!(statement, Statement::Query { on: true, .. });
        let held = choices(Reads::Held, joined);
        let chosen = choices(Reads::Chosen, joined);
        let mut tx = db.begin().unwrap();
        let first = match &statement {
            Statement::Query { on, .. } => {
                let got = layer(&mut tx, &scanned, &held, 16, u64::MAX);
                // A join's rows come in the loops' order.
                if *on { got.map(sorted) } else { got }
            }
            _ => layer(&mut tx, &scanned, &held, 16, u64::MAX).map(|_| table_rows(&mut tx, "sc")),
        };
        let want = match &statement {
            Statement::Query { on: true, .. } => want.map(sorted),
            _ => want,
        };
        assert_eq!(first, want, "{scanned}");
        drop(tx);
        match &first {
            Ok(_) => ran += 1,
            Err(_) => failed += 1,
        }
        // Check 2: the plan chosen, at three factors and two budgets.
        let mut spans = Vec::new();
        match &statement {
            Statement::Query { filter, .. }
            | Statement::Delete(filter)
            | Statement::Update(_, filter) => {
                range_spans(filter, &mut spans);
            }
        }
        // Two budgets for a join, whose held table they decide.
        let budgets: &[u64] = match &statement {
            Statement::Query { on: true, .. } => &[0, u64::MAX],
            _ => &[u64::MAX],
        };
        for factor in [0, 16, u64::MAX] {
            for &budget in budgets {
                let mut tx = db.begin().unwrap();
                let got = match &statement {
                    Statement::Query { .. } => {
                        layer(&mut tx, &indexed, &chosen, factor, budget).map(sorted)
                    }
                    _ => layer(&mut tx, &indexed, &chosen, factor, budget)
                        .map(|_| table_rows(&mut tx, "ix")),
                };
                let Ok(want) = &first else {
                    continue;
                };
                let want = sorted(want.clone());
                match got {
                    Ok(got) => assert_eq!(sorted(got), want, "{indexed} at {factor}, {budget}"),
                    Err((what, span)) => {
                        // The one exception: a subquery that makes a range, run when the
                        // read opens where no row reached it.
                        let inside = spans.iter().any(|s| s.0 <= span.0 && span.1 <= s.1);
                        assert!(
                            inside,
                            "{indexed} at {factor}: {what} at {span:?}, where the scan ran"
                        );
                        exceptions += 1;
                    }
                }
            }
        }
        // Check 3: a correlated select item, run again with its values written in.
        if let (
            Ok(result),
            Statement::Query {
                item: Some(X::Item(sub)),
                from: None,
                on: false,
                ..
            },
        ) = (&first, &statement)
            && sub.reach > 0
        {
            let mut tx = db.begin().unwrap();
            for got in result {
                let Value::Integer(id) = got[0] else {
                    unreachable!("an id")
                };
                let row = &rows[id as usize];
                if row
                    .iter()
                    .any(|v| matches!(v, Value::Real(r) if !r.is_finite()))
                {
                    continue;
                }
                let text = constant_text(sub, row);
                let alone = layer(&mut tx, &text, &choices(Reads::Held, false), 16, u64::MAX)
                    .unwrap_or_else(|f| panic!("{text}: {f:?}"));
                assert_eq!(alone, [[got[1].clone()]], "{text}");
                checked_constants += 1;
            }
        }
    }
    let met = MET.with(|m| m.take());
    eprintln!(
        "sub_oracle: {ran} ran, {failed} failed, {exceptions} exceptions, \
         {checked_constants} values checked with constants, kinds {kinds:?}, \
         quantified {met:?}"
    );
    assert!(ran > 120 && failed > 10, "{ran} ran, {failed} failed");
    assert!(
        exceptions > 0,
        "a subquery that makes a range failed where no row reached it"
    );
    assert!(checked_constants > 50, "{checked_constants}");
    assert!(kinds.iter().all(|&k| k > 10), "{kinds:?}");
    // Quantified comparisons evaluated over no rows, of a NULL operand, over a NULL
    // value that left them undecided and decided by a value, each many times.
    assert!(met.iter().all(|&k| k > 10), "{met:?}");
}

/// `rows` sorted by their text.
fn sorted(mut rows: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    rows.sort_by_key(|r| format!("{r:?}"));
    rows
}
