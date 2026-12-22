//! Random statements with subqueries against a reference written apart
//! (`docs/sql-subqueries-plan.md`, sections 13 and 17, `sub_oracle`), on `oracle`'s twins:
//! `ix` with indexes and `sc` with none, of `model`'s columns and rows.
//!
//! A statement holds one to three subqueries, of each form, uncorrelated and correlated,
//! the forms over a row of two columns among them (`docs/sql-row-values-plan.md`: a row
//! subquery, `IN` and the quantified comparisons), and a compound of two arms among their
//! subqueries (`docs/sql-union-plan.md`: a second `SELECT` of the same item under `UNION`
//! or `UNION ALL`, its `WHERE` of its own, either arm correlated or both),
//! nested to three, in a select item, a `WHERE` and an `ON`; their own `WHERE`s are
//! `oracle`'s usable conjuncts, comparisons with a captured value or with a scalar
//! subquery, sets, and `model`'s random BOOLEANs. A share has a subquery in `FROM` as the
//! statement's source, a share joins the source to itself with the subqueries in the
//! `ON`, and a share is a write.
//!
//! **The reference** runs every query over the rows in memory by plain loops, its
//! expressions by `model`'s evaluator: a subquery when an expression's evaluation reaches
//! it, an uncorrelated one once and its result kept, a scalar of more than one row an
//! error at the subquery, a `WHERE`'s conjuncts taken in turn, stopping at the first that
//! is not TRUE (`model::keeps`); a compound's rows its first arm's and then its second's,
//! a plain `UNION`'s each once by the item's columns, the first met kept.
//!
//! 1. **Every query scanned and held** (`Reads::Held`, on `sc`) gives exactly what the
//!    reference gives: the rows in their order, or the error at its span. It takes a
//!    filter's conjuncts in the order written, as the reference does
//!    (`docs/sql-filter-order-plan.md`, section 9); the others in the default order, those
//!    that cannot fail first, held to the first wherever it runs, which holds that plan's
//!    section 3.
//! 2. **The plan chosen** (on `ix`), at three factors and two budgets, gives the same
//!    rows wherever the first runs; but where it fails inside a subquery that makes a
//!    range and the first never ran it, which is counted and must happen
//!    (assumption 6). So does the plan chosen at the factor of the table's length, and
//!    the statement planned with the other sections of `docs/sql-heuristics-plan.md` at
//!    the three factors (its section 13): with none (`Tuning::NONE`), or for a join, whose
//!    loops as written are planned with none, with every one (`Tuning::ALL`). A share is
//!    planned with every candidate made a join, and again with the loops as written and
//!    the new reads forced, so that a table held is keyed wherever an equality allows, a
//!    set made a join among them (`docs/sql-new-reads-plan.md`, section 18), each at the
//!    three factors.
//! 3. **Each correlated subquery of a select item**, run again as a statement with its
//!    captured values written in as constants for each row of a statement that ran,
//!    gives the same value.
//! 5. **A made read in its index's order** (`docs/sql-ordered-reads-plan.md`, sections 9
//!    and 17), a test of its own: scalar subqueries drawn apart, each correlated by an
//!    equality on the first column of an index of `ix` and sorted by its next, `LIMIT 1`,
//!    under a random condition of their own; on `ix` as chosen and forced in order at
//!    three factors and under the one-row budget, each the rows `sc` gives scanned and
//!    held, by the rule of ties: the item is the key itself, so that any row of a tie
//!    gives its value (the sort leaves equal keys in row id order, the index in the order
//!    of its later columns).
//! 4. **Every other statement planned under `Counts::Always`** (`docs/sql-counts-plan.md`,
//!    section 12), each table's read by cost, every range counted, and as each of its
//!    first four candidates, gives what the second gives, with its exception: a
//!    subquery's block, always estimated, counts its candidates whatever their number.
//!
//! Every query's run that hands the rows of a subquery in `FROM` on gives the rows it gives
//! with every one held, in the same order (`docs/sql-from-rows-plan.md`, section 6,
//! `support::run_both`, counted).
//!
//! The first and the third hold a statement's result, which a rewrite of subqueries into
//! joins must leave as it is; the second's count of the exception holds this plan's way.

use std::collections::HashMap;

use super::model::{self, COLUMNS, E, Failure, Gen, K, e, truth, write};
use super::oracle::{conjunct, equality, twins};
use super::support::{ANALYSED_SEED, Facts, SUBJOINED_SEED, check_known, made_joins, subjoined};
use super::support::{Sim, both, run_both, setup_tables};
use crate::model::tables::{Tx, Type, Value};
use crate::sql::exec::Factor;
use crate::sql::exec::note::{self, Rule};
use crate::sql::plan::{Choices, Counts, InOrder, LoopOrder, NewReads, Pick, Reads, Tuning};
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
    /// `(x0, x1) op (SELECT c0, c1 ...)`, a row subquery: its one row, NULLs for none,
    /// an error at the subquery for a second.
    RowScalar {
        pair: Pair,
        op: &'static str,
    },
    /// `(x0, x1) [NOT] IN (SELECT c0, c1 ...)`.
    RowIn {
        pair: Pair,
        negated: bool,
    },
    /// `(x0, x1) op ANY (SELECT c0, c1 ...)`, `SOME` or `ALL`.
    RowQuantified {
        pair: Pair,
        op: &'static str,
        word: &'static str,
    },
}

/// The current row's columns of a row of two and the subquery's columns compared with
/// them: each the same column, or an INTEGER one against the REAL one.
type Pair = ([usize; 2], [usize; 2]);

impl Form {
    /// Whether it is a quantified comparison's `ALL`.
    fn all(&self) -> bool {
        matches!(
            self,
            Form::Quantified { word: "ALL", .. } | Form::RowQuantified { word: "ALL", .. }
        )
    }

    /// The columns of a form over a row.
    fn pair(&self) -> Option<Pair> {
        match self {
            Form::RowScalar { pair, .. }
            | Form::RowIn { pair, .. }
            | Form::RowQuantified { pair, .. } => Some(*pair),
            _ => None,
        }
    }
}

/// A subquery: its number among the statement's, its alias, its form, its `WHERE`'s
/// conjuncts, a second arm if it is a compound, how many queries out it reads beyond
/// itself (0 for an uncorrelated one), whether it is sorted by its `id`, descending (with
/// no `LIMIT`, which no form's value rests on), and its span once written.
#[derive(Debug, Clone)]
struct Sub {
    id: usize,
    alias: String,
    form: Form,
    filter: Vec<X>,
    union: Option<Box<Arm>>,
    reach: usize,
    ordered: bool,
    span: (usize, usize),
}

/// A compound's second arm (`docs/sql-union-plan.md`): the same item of the twin by the
/// same alias, after `UNION ALL` if `all` is set, else a plain `UNION`, and its own
/// `WHERE`'s conjuncts.
#[derive(Debug, Clone)]
struct Arm {
    all: bool,
    filter: Vec<X>,
}

impl Form {
    /// The columns a compound of this form compares its rows by: its item's, none for
    /// `EXISTS`'s `1`; `None` for an aggregate's, of which no compound is made.
    fn item_columns(&self) -> Option<Vec<usize>> {
        match self {
            Form::Scalar(Item::Column(c, _)) | Form::In(c, _) | Form::Quantified { c, .. } => {
                Some(vec![*c])
            }
            Form::Exists => Some(Vec::new()),
            Form::RowScalar { pair, .. }
            | Form::RowIn { pair, .. }
            | Form::RowQuantified { pair, .. } => Some(pair.1.to_vec()),
            Form::Scalar(_) => None,
        }
    }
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
    /// What draws the equalities [`G::with_an_equality`] adds, apart from `g`, so that
    /// every statement drawn before they were added is drawn as it was.
    extra: &'a mut Rng,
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
            11..=12 if depth > 0 => {
                let negated = self.g.rng.one_in(3);
                let form = self.row_form();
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

    /// A form over a row of two columns: a row subquery, `IN` or a quantified comparison.
    fn row_form(&mut self) -> Form {
        let mut pair = ([0; 2], [0; 2]);
        for k in 0..2 {
            let x = self.column();
            pair.0[k] = x;
            pair.1[k] = match COLUMNS[x].1 {
                Type::Integer if self.g.rng.one_in(3) => 2,
                Type::Real if self.g.rng.one_in(3) => 1,
                _ => x,
            };
        }
        let op = self.g.pick(&["=", "<>", "<", "<=", ">", ">="]);
        match self.g.rng.below(3) {
            0 => Form::RowScalar { pair, op },
            1 => Form::RowIn {
                pair,
                negated: self.g.rng.one_in(3),
            },
            _ => Form::RowQuantified {
                pair,
                op,
                word: self.g.pick(&["ANY", "SOME", "ALL", "ALL"]),
            },
        }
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

    /// A subquery of `form` of the query at the top of `aliases`: one time in four, where
    /// its item is columns, a compound of two arms.
    fn sub(&mut self, form: Form, depth: u32) -> Sub {
        self.left = self.left.saturating_sub(1);
        let id = self.next;
        self.next += 1;
        let alias = format!("s{id}");
        self.aliases.push(alias.clone());
        let filter = self.arm_filter(depth);
        let union = (form.item_columns().is_some() && self.g.rng.one_in(4)).then(|| {
            let all = self.g.rng.one_in(2);
            Box::new(Arm {
                all,
                filter: self.arm_filter(depth),
            })
        });
        self.aliases.pop();
        let arms = filter.iter().chain(union.iter().flat_map(|a| &a.filter));
        let reach = arms.map(X::reach).max().unwrap_or(0);
        // Sorted, drawn by `extra`, so that the statements drawn before are drawn as they
        // were: the sort keys its holder does not read (`docs/sql-proofs-plan.md`,
        // section 9).
        let ordered = union.is_none()
            && !matches!(form, Form::Scalar(Item::Column(_, true)))
            && self.extra.one_in(3);
        Sub {
            id,
            alias,
            form,
            filter,
            union,
            reach,
            ordered,
            span: (0, 0),
        }
    }

    /// `filter` with, one time in two, `oracle`'s column equal to a column at a place
    /// drawn as it comes, through which a condition beside it, a captured value's among
    /// them, is inferred (`docs/sql-conditions-plan.md`, section 8). Drawn by `extra`.
    fn with_an_equality(&mut self, filter: &mut Vec<X>) {
        let mut extra = Gen { rng: self.extra };
        if !extra.rng.one_in(2) {
            return;
        }
        let at = extra.rng.upto(filter.len() as u64) as usize;
        filter.insert(at, X::Model(equality(&mut extra).0));
    }

    /// An arm's `WHERE`: zero to two conjuncts, and one in two correlated with the query
    /// around it, in the column the form reads; and now and then an equality more.
    fn arm_filter(&mut self, depth: u32) -> Vec<X> {
        let n = self.g.rng.below(2) + u64::from(self.g.rng.one_in(4));
        let mut filter: Vec<X> = (0..n).map(|_| self.conjunct(depth)).collect();
        let here = self.aliases.len();
        if self.g.rng.one_in(2) {
            let c = self.column();
            let level = 1 + self.g.rng.below(here as u64 - 1).min(1) as usize;
            filter.push(X::Outer("=", c, level));
        }
        self.with_an_equality(&mut filter);
        filter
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
        if let Some((xs, _)) = sub.form.pair() {
            let row = format!(
                "({}, {})",
                outer_column(self, xs[0]),
                outer_column(self, xs[1])
            );
            out.push_str(&row);
            match sub.form {
                Form::RowScalar { op, .. } => out.push_str(&format!(" {op} ")),
                Form::RowIn { negated, .. } => {
                    out.push_str(if negated { " NOT IN " } else { " IN " })
                }
                Form::RowQuantified { op, word, .. } => out.push_str(&format!(" {op} {word} ")),
                _ => unreachable!("a form over a row"),
            }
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
            Form::RowScalar { pair, .. }
            | Form::RowIn { pair, .. }
            | Form::RowQuantified { pair, .. } => {
                format!("{a}.{}, {a}.{}", COLUMNS[pair.1[0]].0, COLUMNS[pair.1[1]].0)
            }
        };
        out.push_str(&format!("(SELECT {item} FROM {} {a}", self.table));
        if !sub.filter.is_empty() {
            out.push_str(" WHERE ");
            self.conjuncts(&mut sub.filter, out);
        }
        // The second arm goes by the same alias, in a scope of its own.
        if let Some(arm) = &mut sub.union {
            let op = if arm.all { "UNION ALL" } else { "UNION" };
            out.push_str(&format!(" {op} SELECT {item} FROM {} {a}", self.table));
            if !arm.filter.is_empty() {
                out.push_str(" WHERE ");
                self.conjuncts(&mut arm.filter, out);
            }
        }
        if sub.ordered {
            out.push_str(&format!(" ORDER BY {a}.id DESC"));
        }
        // The compound's `LIMIT`, after its last arm.
        if let Form::Scalar(Item::Column(_, true)) = sub.form {
            out.push_str(" LIMIT 1");
        }
        out.push(')');
        self.aliases.pop();
        // A scalar's, a row subquery's and an `EXISTS`'s span is its own; an `IN`'s the
        // whole form's.
        sub.span = match sub.form {
            Form::In(..)
            | Form::Quantified { .. }
            | Form::RowIn { .. }
            | Form::RowQuantified { .. } => (start, out.len()),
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
    /// A row subquery's one row.
    Row([Value; 2]),
    /// The rows of an `IN` or a quantified comparison of a row.
    Rows(Vec<[Value; 2]>),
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

/// Two rows of two compared by `op`, the pairs' columns `xs`, by the row values plan's
/// section 4: `=` the `AND` of the pairs and `<>` their `OR`; the other four by the
/// first pair that is not equal, NULL if it holds a NULL.
fn compare_row(op: &'static str, xs: [usize; 2], x: &[Value; 2], r: &[Value; 2]) -> Option<bool> {
    let equal: Vec<Option<bool>> = (0..2).map(|k| compare("=", xs[k], &x[k], &r[k])).collect();
    match op {
        "=" | "<>" => {
            let pairs = equal.iter().map(|e| e.map(|e| e == (op == "=")));
            let decides = op == "<>";
            let mut null = false;
            for p in pairs {
                match p {
                    Some(b) if b == decides => return Some(decides),
                    Some(_) => {}
                    None => null = true,
                }
            }
            (!null).then_some(!decides)
        }
        _ => {
            for k in 0..2 {
                match equal[k]? {
                    true => {}
                    false => return compare(op, xs[k], &x[k], &r[k]),
                }
            }
            Some(matches!(op, "<=" | ">="))
        }
    }
}

thread_local! {
    /// What the reference met of the forms over a row: a row subquery, `IN` of a row, a
    /// quantified comparison of a row, an operand that holds a NULL.
    static ROWS_MET: std::cell::Cell<[usize; 4]> = const { std::cell::Cell::new([0; 4]) };
}

/// Counts one of [`ROWS_MET`]'s cases.
fn row_met(i: usize) {
    ROWS_MET.with(|m| {
        let mut counts = m.get();
        counts[i] += 1;
        m.set(counts);
    });
}

impl Reference<'_> {
    /// A form over a row of two (`docs/sql-row-values-plan.md`, section 6), for the
    /// current row `row`: a row subquery's one row read, two at most; an `IN`'s and a
    /// quantified comparison's rows, every one of an uncorrelated subquery, kept, and of
    /// a correlated one until one decides it, as the layer reads them.
    fn row_form(
        &mut self,
        sub: &Sub,
        row: &[Value],
        stack: &[&[Value]],
    ) -> Result<Option<bool>, Failure> {
        let (xs, cs) = sub.form.pair().expect("a form over a row");
        let x = [row[xs[0]].clone(), row[xs[1]].clone()];
        if x.iter().any(Value::is_null) {
            row_met(3);
        }
        let take = |row: &[Value]| [row[cs[0]].clone(), row[cs[1]].clone()];
        match sub.form {
            Form::RowScalar { op, .. } => {
                row_met(0);
                let kept = match self.kept.get(&sub.id) {
                    Some(Kept::Row(r)) if sub.reach == 0 => Some(r.clone()),
                    _ => None,
                };
                let r = match kept {
                    Some(r) => r,
                    None => {
                        let mut rows = Vec::new();
                        self.run(sub, stack, |row| {
                            rows.push(take(row));
                            Ok(rows.len() < 2)
                        })?;
                        if rows.len() > 1 {
                            return Err((
                                "a subquery of more than one row where a row value stands",
                                sub.span,
                            ));
                        }
                        let r = rows.pop().unwrap_or([Value::Null, Value::Null]);
                        if sub.reach == 0 {
                            self.kept.insert(sub.id, Kept::Row(r.clone()));
                        }
                        r
                    }
                };
                Ok(compare_row(op, xs, &x, &r))
            }
            Form::RowIn { negated, .. } => {
                row_met(1);
                let rows =
                    self.rows_of(sub, stack, |r| compare_row("=", xs, &x, r) == Some(true))?;
                if rows.is_empty() {
                    return Ok(Some(negated));
                }
                let mut null = false;
                for r in &rows {
                    match compare_row("=", xs, &x, r) {
                        Some(true) => return Ok(Some(!negated)),
                        Some(false) => {}
                        None => null = true,
                    }
                }
                Ok(if null { None } else { Some(negated) })
            }
            Form::RowQuantified { op, .. } => {
                row_met(2);
                let all = sub.form.all();
                let decides = |r: &[Value; 2]| compare_row(op, xs, &x, r).map(|b| b != all);
                let rows = self.rows_of(sub, stack, |r| decides(r) == Some(true))?;
                let mut null = false;
                for r in &rows {
                    match decides(r) {
                        Some(true) => return Ok(Some(!all)),
                        Some(false) => {}
                        None => null = true,
                    }
                }
                Ok((!null).then_some(all))
            }
            _ => unreachable!("a form over a row"),
        }
    }

    /// The rows of a form over a row's subquery, its two columns: every row of an
    /// uncorrelated one, kept; of a correlated one, rows until one for which `stop` holds.
    fn rows_of(
        &mut self,
        sub: &Sub,
        stack: &[&[Value]],
        stop: impl Fn(&[Value; 2]) -> bool,
    ) -> Result<Vec<[Value; 2]>, Failure> {
        let (_, cs) = sub.form.pair().expect("a form over a row");
        let take = |row: &[Value]| [row[cs[0]].clone(), row[cs[1]].clone()];
        if sub.reach == 0 {
            if let Some(Kept::Rows(rows)) = self.kept.get(&sub.id) {
                return Ok(rows.clone());
            }
            let mut rows = Vec::new();
            self.run(sub, stack, |row| {
                rows.push(take(row));
                Ok(true)
            })?;
            self.kept.insert(sub.id, Kept::Rows(rows.clone()));
            return Ok(rows);
        }
        let mut rows = Vec::new();
        self.run(sub, stack, |row| {
            let r = take(row);
            let done = stop(&r);
            rows.push(r);
            Ok(!done)
        })?;
        Ok(rows)
    }

    /// Whether a filter of `list` keeps the rows `stack`, the current one last, as the
    /// layer tests a filter (`model::keeps`): its conjuncts in turn, a model expression's
    /// as the binder splits it (`model::filter_conjuncts`), stopping at the first that is
    /// not TRUE; TRUE where every one is.
    fn all(&mut self, list: &[X], stack: &[&[Value]]) -> Result<Option<bool>, Failure> {
        for x in list {
            let kept = match x {
                X::Model(expr) => {
                    let row = *stack.last().unwrap();
                    model::keeps(&model::filter_conjuncts(expr), row)?
                }
                x => truth(&self.x(x, stack)?) == Some(true),
            };
            if !kept {
                return Ok(Some(false));
            }
        }
        Ok(Some(true))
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
                    Form::RowScalar { .. } | Form::RowIn { .. } | Form::RowQuantified { .. } => {
                        self.row_form(sub, row, stack)?
                    }
                    Form::Scalar(_) => unreachable!("a scalar is compared"),
                };
                Value::from_truth(value.map(|b| b != *negated))
            }
            X::Item(sub) => match sub.form {
                Form::Quantified { x, .. } => {
                    Value::from_truth(self.quantified(sub, &row[x], stack)?)
                }
                Form::RowScalar { .. } | Form::RowIn { .. } | Form::RowQuantified { .. } => {
                    Value::from_truth(self.row_form(sub, row, stack)?)
                }
                _ => self.scalar(sub, stack)?,
            },
        })
    }

    /// The rows of the twin `sub` keeps, each given to `each` until it answers `false`:
    /// for a compound, its first arm's and then its second's, the second not read once
    /// `each` has answered `false`; under a plain `UNION`, a row whose item's columns
    /// equal those of a row given before (NULL equal to NULL) passed over.
    fn run(
        &mut self,
        sub: &Sub,
        stack: &[&[Value]],
        mut each: impl FnMut(&[Value]) -> Result<bool, Failure>,
    ) -> Result<(), Failure> {
        let rows = self.rows;
        let once = sub.union.as_ref().is_some_and(|arm| !arm.all);
        if let Some(arm) = &sub.union {
            union_met(sub, arm);
        }
        let columns = sub.form.item_columns().unwrap_or_default();
        let mut given: Vec<Vec<Value>> = Vec::new();
        let arms = std::iter::once(&sub.filter).chain(sub.union.iter().map(|arm| &arm.filter));
        for filter in arms {
            for row in rows {
                let mut inner = stack.to_vec();
                inner.push(row);
                if self.all(filter, &inner)? != Some(true) {
                    continue;
                }
                if once {
                    let item: Vec<Value> = columns.iter().map(|&c| row[c].clone()).collect();
                    let same = |g: &Vec<Value>| {
                        (columns.iter().enumerate()).all(|(k, &c)| match (&g[k], &item[k]) {
                            (Value::Null, Value::Null) => true,
                            (Value::Null, _) | (_, Value::Null) => false,
                            (a, b) => compare("=", c, a, b) == Some(true),
                        })
                    };
                    if given.iter().any(same) {
                        continue;
                    }
                    given.push(item);
                }
                if !each(row)? {
                    return Ok(());
                }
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
    /// What the reference ran of compounds: a plain `UNION`, a `UNION ALL`, one
    /// correlated, and one whose two arms are each correlated.
    static UNIONS_MET: std::cell::Cell<[usize; 4]> = const { std::cell::Cell::new([0; 4]) };
}

/// Counts a run of the compound `sub`, whose second arm is `arm`.
fn union_met(sub: &Sub, arm: &Arm) {
    let reach = |list: &[X]| list.iter().map(X::reach).max().unwrap_or(0);
    UNIONS_MET.with(|m| {
        let mut counts = m.get();
        counts[usize::from(arm.all)] += 1;
        if sub.reach > 0 {
            counts[2] += 1;
        }
        if reach(&sub.filter) > 0 && reach(&arm.filter) > 0 {
            counts[3] += 1;
        }
        m.set(counts);
    });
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
            matches!(sub.form, Form::In(..) | Form::Quantified { .. })
                || sub.form.pair().is_some()
                || sub.reach > 0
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
                if model::keeps(&model::filter_conjuncts(conjunct), row)? {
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
    factor: impl Into<Factor>,
    budget: u64,
) -> Result<Vec<Vec<Value>>, Failure> {
    let prepared = sql::prepare(text).unwrap_or_else(|err| panic!("{text}: {err}"));
    let plan = match sql::create_plan_with(tx, &prepared, &Params::new(), choices) {
        Ok(plan) => plan,
        Err(err) => panic!("{text}: {err:?}"),
    };
    super::support::check_text(&plan);
    match run_both(tx, plan, factor, budget) {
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
                if let Some(arm) = &sub.union {
                    range_spans(&arm.filter, out);
                }
            }
            X::Sub(sub, true) => {
                range_spans(&sub.filter, out);
                if let Some(arm) = &sub.union {
                    range_spans(&arm.filter, out);
                }
            }
            _ => {}
        }
    }
}

#[test]
fn random_statements_against_a_reference() {
    let mut facts = Facts::default();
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
        ..Default::default()
    };
    let (mut ran, mut failed, mut exceptions, mut checked_constants) = (0, 0, 0, 0);
    // The statements a condition was inferred in, planned on `ix` as chosen.
    let mut inferred = 0;
    // The statements a subquery's holder left something of it unread in, its sort keys
    // or a plain `UNION` (`docs/sql-proofs-plan.md`, section 9).
    let mut unread = 0;
    // The statements a subquery in `FROM` was merged in, and carried into.
    let (mut merged, mut carried, mut merged_runs) = (0, 0, 0);
    // Check 4's plans that counted a range, the statements whose first and second
    // candidates' plans differed, and the plans run.
    let (mut counted, mut two_candidates, mut picks_ran) = (0, 0, 0);
    // A share planned again after `ANALYZE`, drawn apart (`docs/sql-statistics-plan.md`,
    // section 12), and those whose plan read a table's rows from its statistics.
    let mut share = Rng::new(ANALYSED_SEED);
    let (mut analysed_ran, mut analysed_met) = (0, 0);
    // A share planned again with every candidate made a join, drawn apart
    // (`docs/sql-subquery-joins-plan.md`, section 18), and those a rule fired on.
    let mut joined_share = Rng::new(SUBJOINED_SEED);
    let (mut subjoined_ran, mut subjoined_met) = (0, 0);
    // Those of the share whose plan, the new reads forced, made a subquery a join and held a
    // table keyed.
    let mut sets_keyed = 0;
    let mut extra = Rng::new(seed.unwrap_or(20_261_126) ^ 0x5eed);
    // Check 2's runs held against the first with the other sections of
    // `docs/sql-heuristics-plan.md`, and as chosen at the factor of the table's length (its
    // section 13).
    let (mut other_tuning, mut measured) = (0, 0);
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
            extra: &mut extra,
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
                    union: None,
                    reach: 0,
                    ordered: false,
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
                    if g.g.rng.one_in(2) {
                        let form = g.row_form();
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
        // As written, as the reference takes a filter's conjuncts
        // (`docs/sql-filter-order-plan.md`, section 9).
        let held = super::support::written(&choices(Reads::Held, joined));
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
        if let (Ok(rows), Statement::Query { on, .. }) = (&first, &statement) {
            // A join's rows are sorted here: their order is not checked.
            check_known(&tx, &scanned, rows, !*on, &mut facts);
        }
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
        note::rules();
        let prepared = sql::prepare(&indexed).unwrap();
        sql::create_plan_with(&db.begin().unwrap(), &prepared, &Params::new(), &chosen).unwrap();
        let fired = note::rules();
        inferred += usize::from(fired[Rule::Inferred as usize] > 0);
        unread += usize::from(fired[Rule::Holder as usize] > 0);
        merged += usize::from(fired[Rule::FromMerged as usize] > 0);
        merged_runs += usize::from(fired[Rule::FromMergedRun as usize] > 0);
        carried += usize::from(fired[Rule::Carried as usize] > 0);
        // Two budgets for a join, whose held table they decide.
        let budgets: &[u64] = match &statement {
            Statement::Query { on: true, .. } => &[0, u64::MAX],
            _ => &[u64::MAX],
        };
        // The plan under `choices` at `factor` and `budget` against the first: the same
        // rows, or a failure inside a subquery that makes a range, which it counts. Where
        // `analysed`, every table is analysed first in the transaction it runs in
        // (`docs/sql-statistics-plan.md`, section 12). Gives whether it was held against the
        // first, which ran.
        let mut against_first = |choices: &Choices, factor: Factor, budget: u64, analysed: bool| {
            let mut tx = db.begin().unwrap();
            if analysed {
                let analyze = sql::prepare("ANALYZE").unwrap();
                sql::execute(&mut tx, &analyze, &Params::new()).unwrap();
            }
            let got = match &statement {
                Statement::Query { .. } => {
                    layer(&mut tx, &indexed, choices, factor, budget).map(sorted)
                }
                _ => layer(&mut tx, &indexed, choices, factor, budget)
                    .map(|_| table_rows(&mut tx, "ix")),
            };
            let Ok(want) = &first else {
                return false;
            };
            let want = sorted(want.clone());
            let context = format!("{indexed} at {factor:?}, {budget}, {choices:?}");
            match got {
                Ok(got) => assert_eq!(sorted(got), want, "{context}"),
                Err((what, span)) => {
                    // The one exception: a subquery that makes a range, run when the read
                    // opens where no row reached it.
                    let inside = spans.iter().any(|s| s.0 <= span.0 && span.1 <= s.1);
                    assert!(inside, "{context}: {what} at {span:?}, where the scan ran");
                    exceptions += 1;
                }
            }
            true
        };
        let fixed = [0, 16, u64::MAX].map(Factor::Fixed);
        for factor in fixed {
            for &budget in budgets {
                against_first(&chosen, factor, budget, false);
            }
        }
        // As chosen at the factor of the table's length, and with the sections of
        // `docs/sql-heuristics-plan.md` the choices leave out at three factors (its section
        // 13): none for one source, every one for a join, whose loops as written are planned
        // with none.
        let other = Choices {
            tuning: Some(if joined { Tuning::ALL } else { Tuning::NONE }),
            ..chosen.clone()
        };
        for &budget in budgets {
            measured += usize::from(against_first(&chosen, Factor::Measured, budget, false));
        }
        for factor in fixed {
            for &budget in budgets {
                other_tuning += usize::from(against_first(&other, factor, budget, false));
            }
        }
        // A share planned again after `ANALYZE`, as chosen, at one factor and the budgets.
        if share.one_in(3) {
            note::analysed_reads();
            for &budget in budgets {
                against_first(&chosen, Factor::Fixed(16), budget, true);
            }
            analysed_ran += 1;
            analysed_met += usize::from(note::analysed_reads() > 0);
        }
        // A share planned again with every candidate made a join, at three factors and the
        // budgets.
        if joined_share.one_in(2) {
            let joins = subjoined(&chosen);
            note::rules();
            sql::create_plan_with(&db.begin().unwrap(), &prepared, &Params::new(), &joins).unwrap();
            subjoined_met += usize::from(made_joins(&note::rules()));
            for factor in fixed {
                for &budget in budgets {
                    against_first(&joins, factor, budget, false);
                }
            }
            subjoined_ran += 1;
            // Every set held keyed (`docs/sql-new-reads-plan.md`, section 18): the loops as
            // written, the new reads forced (the margin off).
            let keyed = Choices {
                order: LoopOrder::Written,
                new_reads: Some(NewReads {
                    margin: false,
                    ..NewReads::ALL
                }),
                ..joins.clone()
            };
            note::rules();
            let plan =
                sql::create_plan_with(&db.begin().unwrap(), &prepared, &Params::new(), &keyed)
                    .unwrap();
            super::support::check_text(&plan);
            let made = made_joins(&note::rules());
            sets_keyed += usize::from(made && format!("{:?}", plan.0).contains("keyed: Keyed"));
            for factor in fixed {
                for &budget in budgets {
                    against_first(&keyed, factor, budget, false);
                }
            }
        }
        // Check 4: every other statement under `Counts::Always`, by cost and as each of its
        // first four candidates, at one factor and the budgets.
        if n % 2 == 1 {
            let mut plans = Vec::new();
            for pick in [
                Pick::Chosen,
                Pick::Nth(0),
                Pick::Nth(1),
                Pick::Nth(2),
                Pick::Nth(3),
            ] {
                let picked = Choices {
                    counts: Some(Counts::Always),
                    pick: Some(pick),
                    ..chosen.clone()
                };
                note::counts();
                let plan =
                    sql::create_plan_with(&db.begin().unwrap(), &prepared, &Params::new(), &picked)
                        .unwrap();
                counted += usize::from(pick == Pick::Chosen && note::counts() > 0);
                plans.push(format!("{:?}", plan.0));
                for &budget in budgets {
                    against_first(&picked, Factor::Fixed(16), budget, false);
                    picks_ran += 1;
                }
            }
            two_candidates += usize::from(plans[1] != plans[2]);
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
    let rows_met = ROWS_MET.with(|m| m.take());
    let unions_met = UNIONS_MET.with(|m| m.take());
    let both = both();
    eprintln!("sub_oracle, handed on: {both:?}");
    assert!(both.handed_on > 0, "{both:?}");
    eprintln!(
        "sub_oracle: {ran} ran, {failed} failed, {exceptions} exceptions, \
         {checked_constants} values checked with constants, kinds {kinds:?}, \
         quantified {met:?}, rows {rows_met:?}, unions {unions_met:?}, {inferred} inferred, \
         {unread} unread, {merged} merged, {carried} carried, {counted} counted, \
         {two_candidates} of two candidates, {picks_ran} picks ran"
    );
    // Check 4 met counted reads and tables of two candidates (`docs/sql-counts-plan.md`,
    // section 12).
    assert!(
        counted > 20 && two_candidates > 10,
        "{counted} counted, {two_candidates} of two candidates"
    );
    eprintln!("sub_oracle: {analysed_ran} analysed, {analysed_met} reading statistics");
    eprintln!(
        "sub_oracle: {subjoined_ran} planned with joins, {subjoined_met} made one, \
         {sets_keyed} made one and held a table keyed"
    );
    assert!(
        subjoined_ran > 50 && subjoined_met > 5 && sets_keyed > 5,
        "{subjoined_ran} planned with joins, {subjoined_met} made one, {sets_keyed} held keyed"
    );
    assert!(
        analysed_ran > 50 && analysed_met > 10,
        "{analysed_ran} analysed, {analysed_met} reading statistics"
    );
    assert!(
        inferred > 20 && unread > 20,
        "{inferred} statements a condition was inferred in, {unread} left something unread"
    );
    // Its share in `FROM` (`docs/sql-from-merge-plan.md`, section 15), a plain subquery,
    // merged; `from_oracle` holds what is carried into one that stays.
    assert!(
        merged > 0,
        "{merged} statements a subquery in FROM was merged in, {carried} carried into"
    );
    eprintln!("sub_oracle: {merged_runs} statements a subquery in FROM was merged into a run");
    eprintln!(
        "sub_oracle: {other_tuning} runs with the other sections, {measured} at the table's \
         length"
    );
    assert!(
        other_tuning > 0 && measured > 0,
        "{other_tuning} runs with the other sections, {measured} at the table's length"
    );
    // Compounds, plain and not, correlated, and with both arms correlated, run many times.
    assert!(unions_met.iter().all(|&k| k > 10), "{unions_met:?}");
    // The forms over a row, each, and an operand that holds a NULL, each many times.
    assert!(rows_met.iter().all(|&k| k > 10), "{rows_met:?}");
    assert!(ran > 120 && failed > 10, "{ran} ran, {failed} failed");
    assert!(
        exceptions > 0,
        "a subquery that makes a range failed where no row reached it"
    );
    assert!(checked_constants > 50, "{checked_constants}");
    assert!(kinds.iter().all(|&k| k > 10), "{kinds:?}");
    // Quantified comparisons evaluated over no rows, of a NULL operand, over a NULL
    // value that left them undecided and decided by a value, each many times: more than
    // 5, since a filter stops at its first conjunct that is not TRUE and reaches fewer
    // of them (`docs/sql-from-merge-plan.md`, "After the measurement"). The bar is the
    // default seed's: at `SUB_ORACLE_SEED=2` one count is 4, with a filter taken in turn
    // and without it, and fails it as it failed the bar of 10 before.
    assert!(met.iter().all(|&k| k > 5), "{met:?}");
    // Its tables have no NOT NULL column and no unique index of NOT NULL columns, and its
    // items are subqueries: no fact is known of its statements, and each is checked.
    facts.require("sub_oracle", &[]);
}

/// `rows` sorted by their text.
fn sorted(mut rows: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    rows.sort_by_key(|r| format!("{r:?}"));
    rows
}

/// Check 5 (`docs/sql-ordered-reads-plan.md`, sections 9 and 17): see the module's
/// documentation. The correlations and keys are those an index of `ix` holds: `n` then `i`
/// (`ix_n_i`), `i` then `r` (`ix_i_r_n`, a range on `r` beside, so that the rule's index is
/// it and not `ix_i`), `o` then `t` (`ix_o_t`).
#[test]
fn made_reads_in_order_give_the_scans_rows() {
    let (_c, _magoi, db) = setup_tables("sql_sub_oracle_made_in_order");
    let mut rng = Rng::new(20_261_130);
    let rows = model::rows(&mut rng, 40);
    let mut tx = db.begin().unwrap();
    twins(&mut tx, &rows);
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    let reference = Choices {
        reads: Reads::Held,
        ..Choices::default()
    };
    let forced = Choices {
        in_order: Some(InOrder {
            margin: false,
            ..InOrder::ALL
        }),
        ..Choices::default()
    };
    let pairs = [
        ("n", "i", ""),
        ("i", "r", " AND b.r IS NOT NULL"),
        ("o", "t", ""),
    ];
    let conditions = [
        "",
        " AND b.r IS NOT NULL",
        " AND b.i > a.i",
        " AND b.t <> 'b'",
    ];
    let (mut ran, mut in_order) = (0, 0);
    for _ in 0..200 {
        let (by, key, steer) = pairs[rng.below(pairs.len() as u64) as usize];
        let condition = conditions[rng.below(conditions.len() as u64) as usize];
        let dir = if rng.one_in(2) { " DESC" } else { "" };
        let column = key;
        let text = |t: &str| {
            format!(
                "SELECT a.id, (SELECT b.{column} FROM {t} b WHERE b.{by} = a.{by}{steer}\
                 {condition} ORDER BY b.{key}{dir} LIMIT 1) FROM {t} a ORDER BY a.id"
            )
        };
        let (scanned, indexed) = (text("sc"), text("ix"));
        let want = layer(&mut tx, &scanned, &reference, 0, u64::MAX);
        let Ok(want) = want else {
            continue;
        };
        ran += 1;
        let prepared = sql::prepare(&indexed).unwrap();
        let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &forced).unwrap();
        let debug = format!("{:?}", plan.0);
        in_order += usize::from(debug.contains("InIndexOrder") || debug.contains("InReverseOrder"));
        for (choices, factor, one_row) in [
            (&Choices::default(), Factor::Measured, false),
            (&forced, Factor::Fixed(0), false),
            (&forced, Factor::Fixed(crate::sql::exec::WALK_FACTOR), false),
            (&forced, Factor::Fixed(u64::MAX), false),
            (&forced, Factor::Fixed(0), true),
        ] {
            let was = crate::sql::exec::order::budget::set(one_row);
            let got = layer(&mut tx, &indexed, choices, factor, u64::MAX);
            crate::sql::exec::order::budget::set(was);
            assert_eq!(
                got,
                Ok(want.clone()),
                "{indexed} at {factor:?}, one row {one_row}"
            );
        }
    }
    eprintln!("sub_oracle, made reads in order: {ran} ran, {in_order} planned in order");
    assert!(ran > 150 && in_order > 50, "{ran} ran, {in_order} in order");
}
