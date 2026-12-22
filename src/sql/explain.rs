//! The text of a plan (`docs/sql-explain-plan.md`, sections 4 to 6): the lines an
//! `EXPLAIN` gives, a row each, and [`Plan`](super::Plan)'s `Display` form, written from
//! a [`Node`] alone. Nothing here reads a transaction: an index's columns come from the
//! `Table` a source or a target holds.
//!
//! - **A line** is its indentation, two spaces a level, and what it says. An operation's
//!   input is indented under it, so that the plan reads from the last thing done to the
//!   first and the reads are the innermost lines; a detail line, a colon after its first
//!   word or words (`filter:`, `index ...:`, `output:`), says more of the line above it.
//! - **An expression is written as SQL, with names**, by a [`Scope`] that turns a
//!   position into a name: a column by its name, a source by its alias, a captured value
//!   as `outer(...)`, a comparison of TEXT with the collation it was settled to, and
//!   parentheses where the dialect's precedence needs them. The writer does not recurse
//!   over an expression, whose bound tree can be some 250 levels tall: it works from a
//!   list of its own ([`Item`]). It recurses once a block inside a block.
//! - **A subquery** is written once, its block under the line that first names it; named
//!   again, it is its number alone.
//! - **What is decided when the statement runs is not here**, since the plan does not
//!   hold it: whether rows are read by id or by a walk, an index read in order that gives
//!   up and sorts, a held table read again, a set read as points or by a scan.
//! - **The numbers are written under `EXPLAIN ESTIMATE` alone** (`docs/sql-estimate-plan.md`,
//!   section 8): an `estimate:` line, the last under each read (its rows read, where the
//!   number came from, its rows kept and its cost; a later step of a join its outer rows
//!   too), under each `join` and each compound (its rows and its cost), as whole numbers
//!   rounded up. `EXPLAIN` alone writes none.
//!
//! The text is for reading and is not promised: what is promised is the column and that
//! each row is a line.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::ops::Bound as Edge;

use sqlparse::ast::LogicalOp;

use super::ResultSet;
use super::expr::aggregate::Aggregate;
use super::expr::func::{AggregateFn, FUNCTIONS, Function, Named};
use super::expr::like::{Part, Pattern};
use super::expr::{ArithmeticOp, Bound, By, Capture, CompareOp, RowForm, Subquery};
use super::plan::estimate::{Estimate, Gathered, Note, Stepped};
use super::plan::index::{Form, Gives, Limit, Operand, RowBound, Template};
use super::plan::{
    Access, Alter, Answered, Derived, Fallback, Fill, FromIndex, Group, Ids, Key, KeysHeld, Node,
    Output, Range, Reading, Rows, Source, Step, Target, Union, Window,
};
use crate::model::tables::{Column, Index, Table, Type, Value};

/// The lines of `node`'s text, from the top, with its numbers where `estimates` says (an
/// `EXPLAIN ESTIMATE`'s).
pub(super) fn lines(node: &Node, estimates: bool) -> Vec<String> {
    let mut writer = Writer {
        lines: Vec::new(),
        written: BTreeSet::new(),
        estimates,
    };
    writer.node(node, 0, &[], None);
    writer.lines
}

/// What an `EXPLAIN` of `node`'s statement gives, or an `EXPLAIN ESTIMATE`'s where
/// `estimates` says: one column, `plan`, of type TEXT, and a row a line.
pub(super) fn result(node: &Node, estimates: bool) -> ResultSet {
    let rows = lines(node, estimates)
        .into_iter()
        .map(|line| vec![Value::Text(line)])
        .collect();
    ResultSet::of(vec!["plan".to_string()], vec![Some(Type::Text)], rows)
}

// The dialect's binding powers (`docs/sqlparse.md`, "Expressions"; `sqlparse`'s
// `parser.rs`): a form written where an operand is parsed with a higher power than its
// own is put in parentheses.

const OR: u8 = 1;
const AND: u8 = 3;
/// A prefix `NOT`, and the operand it takes: everything tighter than `AND`.
const NOT: u8 = 5;
/// The low bound of a `BETWEEN`, which runs up to its `AND`.
const BETWEEN_LOW: u8 = 5;
/// `=`, `<>`, `IS`, `IN`, `LIKE`, `BETWEEN`, and their left operands.
const EQUALITY: u8 = 7;
/// The right operand of one of those.
const EQUALITY_OPERAND: u8 = 8;
/// `<`, `<=`, `>`, `>=`.
const ORDERING: u8 = 9;
const ADD: u8 = 11;
const MULTIPLY: u8 = 13;
/// `COLLATE`, postfix, and the operand it takes.
const COLLATE: u8 = 15;
/// A prefix `-`, and a negative number.
const NEGATE: u8 = 17;
/// A form that needs no parentheses anywhere: a name, a literal, a call, a subquery.
const ATOM: u8 = u8::MAX;

/// The longest TEXT, in characters, and BLOB, in bytes, a literal shows; a longer one is
/// cut there and followed by `...` (assumption 17).
const CUT: usize = 64;

/// The rows of a `VALUES` written, each on a `row:` line (assumption 20).
const VALUES_SHOWN: usize = 8;

/// What a position of a block's row is called, and what its captured values are
/// (section 5): the scope an expression of the block is written in.
struct Scope<'a> {
    /// The name of each position: a column's bare name for one source, `source.column`
    /// in a joined row, a result column's name in a compound's result row.
    names: Vec<String>,
    /// A group row's aggregates, the positions after `names`, each written as its call
    /// in the scope of the row it reads.
    group: Option<(&'a [Aggregate], &'a Scope<'a>)>,
    /// Where each value the block captures comes from, in `around`.
    captures: &'a [Capture],
    /// The scope of the block around a subquery's, where it is named.
    around: Option<&'a Scope<'a>>,
}

impl<'a> Scope<'a> {
    fn new(names: Vec<String>, captures: &'a [Capture], around: Option<&'a Scope<'a>>) -> Self {
        Scope {
            names,
            group: None,
            captures,
            around,
        }
    }

    /// The group row over `self`, the row the group shows: its positions, then
    /// `aggregates`.
    fn grouped(&'a self, aggregates: &'a [Aggregate]) -> Scope<'a> {
        Scope {
            names: self.names.clone(),
            group: Some((aggregates, self)),
            captures: self.captures,
            around: self.around,
        }
    }
}

/// A piece of an expression's text still to write: the writer's list, which stands for
/// the recursion over the expression.
enum Item<'a> {
    /// A bound expression, in parentheses if its own power is below this one.
    Expr(&'a Bound, u8, &'a Scope<'a>),
    /// The value at this position of a scope's row.
    Column(usize, &'a Scope<'a>),
    /// A scope's captured value of this number, `outer(...)`.
    Captured(usize, &'a Scope<'a>),
    /// A subquery named in a scope, `(subquery <n>)`, and a column of a row subquery's,
    /// from 0.
    Subquery(&'a Subquery, &'a Scope<'a>, Option<usize>),
    /// The end of a captured alias's expression.
    AliasEnd,
    Text(String),
    Str(&'static str),
}

/// A line's text as it is made, and the subqueries it is the first to name, each with
/// the scope it is named in.
struct Text<'a> {
    out: String,
    first: Vec<(&'a Subquery, &'a Scope<'a>)>,
}

impl Text<'_> {
    fn new(start: impl Into<String>) -> Self {
        Text {
            out: start.into(),
            first: Vec::new(),
        }
    }
}

/// How a read of one source is written.
enum Read<'a> {
    /// A source read by `access`, the rows `filter` keeps, and the estimate of the block.
    One {
        source: &'a Source,
        access: &'a Access,
        filter: Option<&'a Bound>,
        estimate: &'a Note,
    },
    /// A join's steps in the loops' order, the groups its outer joins fill, how its loops
    /// read in their keys' order give up, and its estimate.
    Join {
        steps: &'a [Step],
        fills: &'a [Fill],
        keys_held: Option<&'a KeysHeld>,
        estimate: &'a Note,
    },
}

/// A query block's parts, but its read: those of a [`Node::Query`] or a [`Node::Join`].
struct Parts<'a> {
    output: &'a [Output],
    order: &'a [Key],
    window: Option<Window>,
    group: Option<&'a Group>,
    distinct: Option<&'a [Option<String>]>,
}

/// The lines written so far, the subqueries written, by number, and whether the numbers
/// are written.
struct Writer {
    lines: Vec<String>,
    written: BTreeSet<usize>,
    estimates: bool,
}

impl Writer {
    /// A line of no expression.
    fn plain(&mut self, depth: usize, text: impl AsRef<str>) {
        self.lines
            .push(format!("{}{}", "  ".repeat(depth), text.as_ref()));
    }

    /// The `estimate:` line of a read of one source, where the numbers are written and the
    /// block was estimated: the rows it gathers, where that number came from, the rows the
    /// block gives and its cost.
    fn read_estimate(&mut self, depth: usize, gathered: Gathered, estimate: Estimate) {
        if self.estimates && !estimate.is_none() {
            let line = format!(
                "estimate: {} rows read ({}), {} kept, cost {}",
                number(gathered.rows),
                gathered.word.text(),
                number(estimate.rows),
                number(estimate.cost)
            );
            self.plain(depth, line);
        }
    }

    /// The `estimate:` line of a join or a compound: its rows and its cost.
    fn block_estimate(&mut self, depth: usize, estimate: Estimate) {
        if self.estimates && !estimate.is_none() {
            let line = format!(
                "estimate: {} rows, cost {}",
                number(estimate.rows),
                number(estimate.cost)
            );
            self.plain(depth, line);
        }
    }

    /// The `estimate:` line of a step of a join: the first's as a read's; a later one's
    /// with the outer rows that reach it, the rows it reads (held once, or read for each
    /// outer row), the rows it gives each outer row and its cost in all.
    fn step_estimate(&mut self, depth: usize, first: bool, stepped: Stepped) {
        if !self.estimates || stepped.is_none() {
            return;
        }
        let (read, kept, cost) = (
            number(stepped.read),
            number(stepped.kept),
            number(stepped.cost),
        );
        let word = stepped.word.text();
        let line = if first {
            format!("estimate: {read} rows read ({word}), {kept} kept, cost {cost}")
        } else {
            let how = match (stepped.each, stepped.keyed) {
                (true, _) => "read each",
                (false, true) => "held and keyed",
                (false, false) => "held",
            };
            // A lookup kept by its values: the values it looks up (section 8).
            let values = match stepped.values {
                Some(values) => format!(" looked up for {} values,", number(values)),
                None => String::new(),
            };
            format!(
                "estimate: for {} outer rows,{values} {read} rows {how} ({word}), {kept} kept, \
                 cost {cost}",
                number(stepped.outer)
            )
        };
        self.plain(depth, line);
    }

    /// `text` at `depth`, then the block of each subquery it named first, under it.
    fn line<'a>(&mut self, depth: usize, text: Text<'a>) {
        self.plain(depth, &text.out);
        for (subquery, scope) in text.first {
            self.subquery(subquery, depth + 1, scope);
        }
    }

    /// A detail line, `<prefix><expression>`, where the plan has the expression.
    fn detail<'a>(
        &mut self,
        depth: usize,
        prefix: &str,
        bound: Option<&'a Bound>,
        scope: &'a Scope<'a>,
    ) {
        if let Some(bound) = bound {
            let mut text = Text::new(prefix);
            self.expr(&mut text, bound, 0, scope);
            self.line(depth, text);
        }
    }

    /// A subquery of an expression: its header, then its block under it, its captured
    /// values found in `naming`, the scope of the line that named it.
    fn subquery<'a>(&mut self, subquery: &'a Subquery, depth: usize, naming: &'a Scope<'a>) {
        // A quantified comparison's edges read from an index, no row of it run
        // (`docs/sql-new-reads-plan.md`, section 9): `its edges from: index t_k: all`.
        if let (Some(read), Node::Query { source, .. }) = (&subquery.edges, &subquery.node) {
            let table = match source {
                Source::Table(table, _) => Some(table),
                Source::System(..) | Source::Derived(_) => None,
            };
            let columns = index_columns(table, &read.index);
            let line = format!(
                "subquery {}, its edges from: index {}: {}",
                subquery.id,
                name(&read.index),
                ranges(&columns, std::slice::from_ref(&read.all))
            );
            self.plain(depth, line);
            return;
        }
        let how = if subquery.is_correlated() {
            "run for each row"
        } else {
            "run at most once"
        };
        self.plain(depth, format!("subquery {}, {how}", subquery.id));
        self.node(&subquery.node, depth + 1, &subquery.captures, Some(naming));
    }

    /// A subquery in `FROM`: its header, then its block, which sees nothing outside it. One its
    /// block reads `first`, and which runs once, has its rows read as they are made
    /// (`docs/sql-from-rows-plan.md`, section 3), unless as many as may be are open when the
    /// statement runs, which no plan tells.
    fn derived(&mut self, derived: &Derived, depth: usize, first: bool) {
        self.written.insert(derived.id);
        let how = match first && derived.once {
            true => "run once, its rows read as they are made",
            false => "run once and held",
        };
        self.plain(depth, format!("subquery {}, in FROM, {how}", derived.id));
        self.node(&derived.node, depth + 1, &[], None);
    }

    /// The lines of `node` from `depth`, a block whose captured values are `captures`,
    /// found in `around`.
    fn node<'a>(
        &mut self,
        node: &'a Node,
        depth: usize,
        captures: &'a [Capture],
        around: Option<&'a Scope<'a>>,
    ) {
        match node {
            Node::Query {
                source,
                access,
                filter,
                output,
                order,
                window,
                group,
                distinct,
                estimate,
            } => {
                let base = Scope::new(one_source(source), captures, around);
                let parts = Parts {
                    output,
                    order,
                    window: *window,
                    group: group.as_deref(),
                    distinct: distinct.as_deref(),
                };
                let read = Read::One {
                    source,
                    access,
                    filter: filter.as_ref(),
                    estimate,
                };
                self.query(parts, read, depth, &base);
            }
            Node::Join {
                steps,
                fills,
                output,
                order,
                window,
                group,
                distinct,
                keys_held,
                estimate,
            } => {
                let base = Scope::new(joined(steps), captures, around);
                let parts = Parts {
                    output,
                    order,
                    window: *window,
                    group: group.as_deref(),
                    distinct: distinct.as_deref(),
                };
                let read = Read::Join {
                    steps,
                    fills,
                    keys_held: keys_held.as_deref(),
                    estimate,
                };
                self.query(parts, read, depth, &base);
            }
            Node::Union(union) => self.union(union, depth, captures, around),
            Node::Insert { table, rows } => self.insert(table, rows, depth),
            Node::Update {
                table,
                access,
                filter,
                set,
                order,
                window,
                estimate,
            } => {
                self.plain(depth, format!("update {}", name(table.0.name())));
                let source = Source::Table(table.0.clone(), table.1.clone());
                let scope = Scope::new(one_source(&source), &[], None);
                let mut text = Text::new("set: ");
                for (i, (column, value)) in set.iter().enumerate() {
                    if i > 0 {
                        text.out.push_str(", ");
                    }
                    let _ = write!(text.out, "{} = ", name(column));
                    self.expr(&mut text, value, 0, &scope);
                }
                self.line(depth + 1, text);
                let d = self.tail(*window, order, depth + 1, &scope);
                self.first_keys(d, first_held(access), order.len());
                self.one(&source, access, filter.as_ref(), d, &scope, true);
                self.read_estimate(d + 1, estimate.gathered(), estimate.estimate());
            }
            Node::Delete {
                table,
                access,
                filter,
                order,
                window,
                estimate,
            } => {
                self.plain(depth, format!("delete from {}", name(table.0.name())));
                let source = Source::Table(table.0.clone(), table.1.clone());
                let scope = Scope::new(one_source(&source), &[], None);
                let d = self.tail(*window, order, depth + 1, &scope);
                self.first_keys(d, first_held(access), order.len());
                self.one(&source, access, filter.as_ref(), d, &scope, true);
                self.read_estimate(d + 1, estimate.gathered(), estimate.estimate());
            }
            Node::CreateTable {
                name: table,
                columns,
                indexes,
            } => {
                self.plain(depth, format!("create table {}", name(table)));
                for column in columns {
                    self.plain(depth + 1, format!("column: {}", column_text(column)));
                }
                for index in indexes {
                    let kind = if index.is_primary() {
                        "PRIMARY KEY"
                    } else if index.is_unique() && index.is_constraint() {
                        "UNIQUE"
                    } else if index.is_unique() {
                        "UNIQUE INDEX"
                    } else {
                        "INDEX"
                    };
                    let line = format!(
                        "index: {} {kind} ({})",
                        name(index.name()),
                        names(index.columns())
                    );
                    self.plain(depth + 1, line);
                }
            }
            Node::DropTable { name: table } => {
                self.plain(depth, format!("drop table {}", name(table)));
            }
            Node::CreateIndex { table, index } => {
                let unique = if index.is_unique() { "unique " } else { "" };
                let line = format!(
                    "create {unique}index {} on {} ({})",
                    name(index.name()),
                    name(table.name()),
                    names(index.columns())
                );
                self.plain(depth, line);
            }
            Node::DropIndex { table, index } => {
                let line = format!("drop index {} on {}", name(index), name(table.name()));
                self.plain(depth, line);
            }
            Node::Analyze { tables } => {
                self.plain(depth, "analyze");
                for table in tables {
                    self.plain(depth + 1, format!("table: {}", name(table.name())));
                }
            }
            Node::AlterTable(alter) => {
                self.plain(depth, format!("alter table {}", name(alter.table.name())));
                match &alter.action {
                    Alter::Add { column, fill } => {
                        let line = format!("add column: {}", column_text(column));
                        self.plain(depth + 1, line);
                        if *fill != Value::Null {
                            self.plain(depth + 1, format!("fill: {}", literal(fill)));
                        }
                    }
                    Alter::Drop { column } => {
                        self.plain(depth + 1, format!("drop column: {}", name(column)));
                    }
                }
            }
            Node::Nothing => self.plain(depth, "nothing"),
        }
    }

    /// A query's block (section 4): its window, sort, `DISTINCT`, `HAVING` and grouping
    /// from the outermost, each one's input under it, then the read; and the `output`
    /// line at the block's own indentation.
    fn query<'a>(&mut self, parts: Parts<'a>, read: Read<'a>, depth: usize, base: &'a Scope<'a>) {
        let group_row = parts.group.map(|group| base.grouped(&group.aggregates));
        let top = group_row.as_ref().unwrap_or(base);
        let mut d = self.tail(parts.window, parts.order, depth, top);
        let held = match &read {
            Read::One { access, .. } => first_held(access),
            Read::Join { keys_held, .. } => keys_held.map(|held| held.count),
        };
        self.first_keys(d, held, parts.order.len());
        if let Some(distinct) = parts.distinct {
            let by: Vec<String> = (parts.output.iter().zip(distinct))
                .filter_map(|(output, collation)| {
                    let collation = collation.as_ref()?;
                    Some(format!("{}{}", name(&output.name), collate(collation)))
                })
                .collect();
            if by.is_empty() {
                self.plain(d, "distinct");
            } else {
                self.plain(d, format!("distinct by {}", by.join(", ")));
            }
            d += 1;
        }
        if let Some(group) = parts.group {
            if let Some(having) = &group.having {
                let mut text = Text::new("having ");
                self.expr(&mut text, having, 0, top);
                self.line(d, text);
                d += 1;
            }
            let mut text = Text::new("group");
            if !group.keys.is_empty() {
                text.out.push_str(" by ");
                self.keys(&mut text, &group.keys, base);
            }
            // The groups given last to first (`docs/sql-ordered-reads-plan.md`, section 12).
            if group.backward {
                text.out.push_str(", last first");
            }
            // Read by hops along an index (`docs/sql-new-reads-plan.md`, section 10).
            if let Some(hops) = &group.hops {
                let _ = write!(text.out, ", by hops of index {}", name(&hops.index));
            }
            self.line(d, text);
            if let Some(budget) = group.hops.as_ref().and_then(|hops| hops.budget) {
                let line = format!("gives up after: {budget} groups, then: its rows");
                self.plain(d + 1, line);
            }
            if !group.aggregates.is_empty() {
                let mut text = Text::new("aggregates: ");
                for (i, aggregate) in group.aggregates.iter().enumerate() {
                    if i > 0 {
                        text.out.push_str(", ");
                    }
                    self.run(&mut text, call(aggregate, base));
                }
                self.line(d + 1, text);
            }
            if let Some(shown) = group.shown {
                let mut text = Text::new("shows: the row of ");
                self.run(&mut text, call(&group.aggregates[shown], base));
                self.line(d + 1, text);
            }
            d += 1;
        }
        match read {
            Read::One {
                source,
                access,
                filter,
                estimate,
            } => {
                // A grouping answered from indexes writes where each aggregate comes from in
                // place of the read (`docs/sql-new-reads-plan.md`, section 9).
                let answered = parts
                    .group
                    .and_then(|g| Some((g, g.from_index.as_deref()?)));
                match answered {
                    Some((group, answered)) => {
                        self.answered(group, answered, source, d - 1, base);
                        self.detail(d, "filter: ", filter, base);
                    }
                    None => self.one(source, access, filter, d, base, true),
                }
                self.read_estimate(d + 1, estimate.gathered(), estimate.estimate());
            }
            Read::Join {
                steps,
                fills,
                keys_held,
                estimate,
            } => {
                self.join(steps, fills, keys_held, d, base);
                self.block_estimate(d + 1, estimate.estimate());
            }
        }
        if !parts.output.is_empty() {
            let mut text = Text::new("output: ");
            for (i, output) in parts.output.iter().enumerate() {
                if i > 0 {
                    text.out.push_str(", ");
                }
                let _ = write!(
                    text.out,
                    "{} {} = ",
                    name(&output.name),
                    type_name(output.ty)
                );
                self.expr(&mut text, &output.value, 0, top);
            }
            self.line(depth, text);
        }
    }

    /// A grouping's aggregates `answered` from indexes of `source`'s table
    /// (`docs/sql-new-reads-plan.md`, section 9), each a line under the `group` line at
    /// `depth`: `count(*) from: the length of index users_pkey`, `count(*) from: index
    /// users_age: age > 35`, `min(age) from: the first of index users_age: all`, `max(at) from:
    /// the last of index orders_user: user_id = 1`; an end's range written as the `WHERE`'s,
    /// the bound past its column's NULLs left out.
    fn answered<'a>(
        &mut self,
        group: &'a Group,
        answered: &'a Answered,
        source: &'a Source,
        depth: usize,
        base: &'a Scope<'a>,
    ) {
        let table = match source {
            Source::Table(table, _) => Some(table),
            Source::System(..) | Source::Derived(_) => None,
        };
        for (aggregate, part) in group.aggregates.iter().zip(&answered.aggregates) {
            let mut text = Text::new("");
            self.run(&mut text, call(aggregate, base));
            let from = match part {
                FromIndex::Count { index, ranges: rs }
                    if matches!(
                        &rs[..],
                        [Range {
                            from: Edge::Unbounded,
                            to: Edge::Unbounded
                        }]
                    ) =>
                {
                    format!("the length of index {}", name(index))
                }
                FromIndex::Count { index, ranges: rs } => {
                    let columns = index_columns(table, index);
                    format!("index {}: {}", name(index), ranges(&columns, rs))
                }
                FromIndex::End {
                    index,
                    prefix,
                    range,
                    max,
                    ..
                } => {
                    let columns = index_columns(table, index);
                    let from = match prefix.is_empty() {
                        true => std::ops::Bound::Unbounded,
                        false => std::ops::Bound::Included(prefix.clone()),
                    };
                    let past_nulls = matches!(&range.from, std::ops::Bound::Excluded(key)
                        if key.len() == prefix.len() + 1 && key[prefix.len()].is_null());
                    let written = Range {
                        from: if past_nulls { from } else { range.from.clone() },
                        to: range.to.clone(),
                    };
                    let end = if *max { "last" } else { "first" };
                    let range = ranges(&columns, std::slice::from_ref(&written));
                    format!("the {end} of index {}: {range}", name(index))
                }
            };
            let _ = write!(text.out, " from: {from}");
            self.line(depth + 1, text);
            // With a filter left: read in the index's order until the filter keeps a row,
            // giving up past its budget onto the rows read and grouped.
            if let FromIndex::End {
                budget: Some(budget),
                ..
            } = part
            {
                self.plain(
                    depth + 2,
                    format!("gives up after: {budget} rows, then: the rows read and grouped"),
                );
            }
        }
    }

    /// Under the `sort` line, where a read in an index's order holds only the first `held`
    /// of the `keys` sort keys (`docs/sql-ordered-reads-plan.md`, section 14): `in order: the
    /// first K of M keys`.
    fn first_keys(&mut self, depth: usize, held: Option<usize>, keys: usize) {
        if let Some(held) = held.filter(|&h| h > 0 && h < keys) {
            self.plain(depth, format!("in order: the first {held} of {keys} keys"));
        }
    }

    /// A tail's `limit` and `sort` lines from `depth`: the depth the lines under them
    /// start at.
    fn tail<'a>(
        &mut self,
        window: Option<Window>,
        order: &'a [Key],
        depth: usize,
        scope: &'a Scope<'a>,
    ) -> usize {
        let mut d = depth;
        if let Some(window) = window {
            let mut line = format!("limit {}", window.count);
            if window.offset > 0 {
                let _ = write!(line, " offset {}", window.offset);
            }
            self.plain(d, line);
            d += 1;
        }
        if !order.is_empty() {
            let mut text = Text::new("sort ");
            self.keys(&mut text, order, scope);
            self.line(d, text);
            d += 1;
        }
        d
    }

    /// Sort keys or a grouping's keys: each its expression, `COLLATE <c>` for a TEXT
    /// one, ` DESC` if descending.
    fn keys<'a>(&mut self, text: &mut Text<'a>, keys: &'a [Key], scope: &'a Scope<'a>) {
        for (i, key) in keys.iter().enumerate() {
            if i > 0 {
                text.out.push_str(", ");
            }
            match &key.collation {
                Some(collation) => {
                    self.expr(text, &key.value, COLLATE, scope);
                    text.out.push_str(&collate(collation));
                }
                None => self.expr(text, &key.value, 0, scope),
            }
            if key.descending {
                text.out.push_str(" DESC");
            }
        }
    }

    /// A read of one source: `scan` or `search`, a subquery in `FROM`'s block, the
    /// index's line, the `ids` line (where `ids` says to) and the filter.
    fn one<'a>(
        &mut self,
        source: &'a Source,
        access: &'a Access,
        filter: Option<&'a Bound>,
        depth: usize,
        scope: &'a Scope<'a>,
        ids: bool,
    ) {
        let word = match access {
            Access::Scan => "scan",
            Access::Index { .. } | Access::Made { .. } | Access::Merged(_) | Access::Skipped(_) => {
                "search"
            }
        };
        self.plain(depth, format!("{word} {}", source_text(source)));
        if let Source::Derived(derived) = source {
            self.derived(derived, depth + 1, true);
        }
        self.access(source, access, depth + 1, scope, ids);
        self.columns(source, index_of(access), depth + 1);
        self.detail(depth + 1, "filter: ", filter, scope);
        self.fallback(source, access, depth + 1, scope);
    }

    /// The `columns:` line of a read of a table that leaves a column out
    /// (`docs/sql-new-reads-plan.md`, section 13): the columns it reads, in the table's order,
    /// or `none`; where it reads `index`, the index its source is read alone through, `rows:`.
    fn columns(&mut self, source: &Source, index: Option<&str>, depth: usize) {
        let Source::Table(table, alias) = source else {
            return;
        };
        // An index read alone (`docs/sql-new-reads-plan.md`, section 14): its rows from the
        // index, in place of the columns read. Any other read of the source (a fallback's scan,
        // another index) reads rows, as the executor's `Fetch::alone` has it.
        let alone = (alias.alone()).filter(|a| index == Some(a.index.as_str()));
        let every: Vec<usize>;
        let read = match (alias.columns(), alone) {
            (Some(read), _) => read,
            (None, Some(_)) => {
                every = (0..table.columns().len()).collect();
                &every
            }
            (None, None) => return,
        };
        let referred = match alone {
            None => alias.referred(),
            Some(_) => &[],
        };
        let names: Vec<String> = (read.iter())
            .map(|&p| match referred.contains(&p) {
                false => name(table.columns()[p].name()),
                true => format!("{} by reference", name(table.columns()[p].name())),
            })
            .collect();
        let line = match (alone.is_some(), names.is_empty()) {
            (true, true) => "rows: none read".to_string(),
            (true, false) => format!("rows: {} from the index", names.join(", ")),
            (false, true) => "columns: none".to_string(),
            (false, false) => format!("columns: {}", names.join(", ")),
        };
        self.plain(depth, line);
    }

    /// The lines of how `source` is read through an index, if it is: the index and its
    /// ranges or its templates, and, if `ids`, the `ids` line.
    fn access<'a>(
        &mut self,
        source: &'a Source,
        access: &'a Access,
        depth: usize,
        scope: &'a Scope<'a>,
        ids: bool,
    ) {
        let table = match source {
            Source::Table(table, _) => Some(table),
            Source::System(..) | Source::Derived(_) => None,
        };
        let read_ids = match access {
            Access::Scan => return,
            Access::Index {
                index,
                ranges: rs,
                ids,
                ..
            } => {
                let columns = index_columns(table, index);
                let line = format!("index {}: {}", name(index), ranges(&columns, rs));
                self.plain(depth, line);
                ids
            }
            Access::Made {
                index, values, ids, ..
            } => {
                let mut text =
                    Text::new(format!("index {}, made when the read opens: ", name(index)));
                self.templates(&mut text, table, index, values, None, scope);
                self.line(depth, text);
                ids
            }
            // Several indexes (`docs/sql-new-reads-plan.md`, section 11): `any of:` or `all
            // of:`, then a part's index line each, its ids sorted.
            Access::Merged(merged) => {
                let word = match merged.all {
                    true => "all of:",
                    false => "any of:",
                };
                self.plain(depth, word);
                for part in &merged.parts {
                    let columns = index_columns(table, &part.index);
                    let line = format!(
                        "index {}: {}",
                        name(&part.index),
                        ranges(&columns, &part.ranges)
                    );
                    self.plain(depth + 1, line);
                }
                &Ids::Sorted
            }
            // Past its first column (`docs/sql-new-reads-plan.md`, section 12): `index x, past
            // a: b = 1`, the ranges of its later columns.
            Access::Skipped(skipped) => {
                let columns = index_columns(table, &skipped.index);
                let (first, rest) = columns.split_first().expect("an index of two columns");
                let line = format!(
                    "index {}, past {first}: {}",
                    name(&skipped.index),
                    ranges(rest, &skipped.ranges)
                );
                self.plain(depth, line);
                &Ids::Sorted
            }
        };
        if ids {
            let line = match read_ids {
                Ids::Any => None,
                Ids::Sorted => Some("ids: sorted"),
                Ids::InIndexOrder => Some("ids: index order"),
                Ids::InReverseOrder => Some("ids: reverse index order"),
            };
            if let Some(line) = line {
                self.plain(depth, line);
            }
        }
    }

    /// The lines of an ordered read's fallback (`docs/sql-heuristics-plan.md`, section 6),
    /// if `access` has one, after the read's own filter: its budget, then the read it gives
    /// up onto, as any read's index line, its ids sorted, and its filter, or `scan` and its
    /// filter where that read is the index read whole, which the executor scans; for a made read
    /// with a budget (`docs/sql-ordered-reads-plan.md`, section 14), `gives up after: N rows,
    /// then: its ranges, sorted`.
    fn fallback<'a>(
        &mut self,
        source: &'a Source,
        access: &'a Access,
        depth: usize,
        scope: &'a Scope<'a>,
    ) {
        if let Access::Made {
            budget: Some(budget),
            ..
        } = access
        {
            let line = format!("gives up after: {budget} rows, then: its ranges, sorted");
            self.plain(depth, line);
            return;
        }
        // A skip's budget of hops (`docs/sql-new-reads-plan.md`, section 12).
        if let (Source::Table(table, _), Access::Skipped(skipped)) = (source, access)
            && let Some(budget) = skipped.budget
        {
            let columns = index_columns(Some(table), &skipped.index);
            let first = columns.first().map_or("", String::as_str);
            let line = format!("gives up after: {budget} values of {first}, then: a scan");
            self.plain(depth, line);
            return;
        }
        let (
            Source::Table(table, _),
            Access::Index {
                then: Some(then), ..
            },
        ) = (source, access)
        else {
            return;
        };
        self.plain(
            depth,
            format!("gives up after: {} rows, then:", then.budget),
        );
        let whole = matches!(
            then.ranges.as_slice(),
            [Range {
                from: Edge::Unbounded,
                to: Edge::Unbounded
            }]
        );
        if whole {
            self.plain(depth + 1, format!("scan {}", source_text(source)));
        } else {
            let columns = index_columns(Some(table), &then.index);
            let line = format!(
                "index {}: {}",
                name(&then.index),
                ranges(&columns, &then.ranges)
            );
            self.plain(depth + 1, line);
            self.plain(depth + 1, "ids: sorted");
        }
        self.detail(depth + 1, "filter: ", then.filter.as_ref(), scope);
    }

    /// A join (section 4): `join`, and under it, where its loops are read in their keys'
    /// order and give up (`docs/sql-ordered-reads-plan.md`, section 14), `gives up after: N
    /// rows of <table>, then:` and the fallback's steps as any join's, or `then: the same
    /// loops, sorted`; then its steps in the loops' order, each group an outer join fills
    /// with NULLs around its steps, the groups nested as they are.
    fn join<'a>(
        &mut self,
        steps: &'a [Step],
        fills: &'a [Fill],
        keys_held: Option<&'a KeysHeld>,
        depth: usize,
        scope: &'a Scope<'a>,
    ) {
        self.plain(depth, "join");
        if let Some(held) = keys_held {
            let first = source_text(&steps[0].source);
            let line = format!("gives up after: {} rows of {first}, then:", held.budget);
            match &held.fallback {
                Fallback::Same => {
                    self.plain(depth + 1, line);
                    self.plain(depth + 2, "the same loops, sorted");
                }
                Fallback::Loops {
                    steps: fell,
                    fills: fell_fills,
                } => {
                    self.plain(depth + 1, line);
                    let parts: Vec<(&'a Source, &'a Reading, Stepped)> = (fell.iter())
                        .map(|f| (&steps[f.source].source, &f.read, Stepped::NONE))
                        .collect();
                    self.loops(&parts, fell_fills, depth + 2, scope);
                }
            }
        }
        let parts: Vec<(&'a Source, &'a Reading, Stepped)> = (steps.iter())
            .map(|s| (&s.source, &s.read, s.estimate))
            .collect();
        self.loops(&parts, fills, depth + 1, scope);
    }

    /// The steps of loops, each its source, its read and its estimate, from `depth`, each
    /// group an outer join fills with NULLs around its steps.
    fn loops<'a>(
        &mut self,
        steps: &[(&'a Source, &'a Reading, Stepped)],
        fills: &'a [Fill],
        depth: usize,
        scope: &'a Scope<'a>,
    ) {
        let mut fills: Vec<&Fill> = fills.iter().collect();
        fills.sort_by_key(|fill| (fill.first, std::cmp::Reverse(fill.last)));
        let mut open: Vec<&Fill> = Vec::new();
        let mut d = depth;
        for (i, &(source, read, estimate)) in steps.iter().enumerate() {
            for fill in fills.iter().filter(|fill| fill.first == i) {
                self.plain(d, "fill with NULLs");
                self.detail(d + 1, "before: ", fill.before.as_ref(), scope);
                open.push(fill);
                d += 1;
            }
            self.step(source, read, estimate, i == 0, d, scope);
            while let Some(fill) = open.last().copied().filter(|fill| fill.last == i) {
                open.pop();
                d -= 1;
                self.detail(d + 1, "after: ", fill.after.as_ref(), scope);
            }
        }
    }

    /// A step of a join, `source` read by `read`: the first read as a read of one source, a
    /// later one held or looked up, with what it keeps of the joined row.
    fn step<'a>(
        &mut self,
        source: &'a Source,
        read: &'a Reading,
        estimate: Stepped,
        first: bool,
        depth: usize,
        scope: &'a Scope<'a>,
    ) {
        match read {
            Reading::Held {
                access,
                filter,
                joining,
                keyed,
            } => {
                if first {
                    self.one(source, access, filter.as_ref(), depth, scope, true);
                } else {
                    self.plain(depth, format!("hold {}", source_text(source)));
                    if let Source::Derived(derived) = source {
                        self.derived(derived, depth + 1, false);
                    }
                    self.access(source, access, depth + 1, scope, false);
                    self.columns(source, index_of(access), depth + 1);
                    self.detail(depth + 1, "filter: ", filter.as_ref(), scope);
                    // A skip's budget, which a held step gives up past as a first one does.
                    self.fallback(source, access, depth + 1, scope);
                }
                // A key's equalities (`docs/sql-new-reads-plan.md`, section 8), joined by
                // `AND`, before the joining conjuncts, which hold them still.
                if let (Some(keyed), Some(joining)) = (keyed, joining) {
                    let conjuncts = crate::sql::plan::joining_conjuncts(joining);
                    let mut text = Text::new("keyed by: ");
                    for (i, part) in keyed.parts.iter().enumerate() {
                        if i > 0 {
                            text.out.push_str(" AND ");
                        }
                        self.expr(&mut text, &conjuncts[part.conjunct], AND, scope);
                    }
                    self.line(depth + 1, text);
                }
                self.detail(depth + 1, "joining: ", joining.as_ref(), scope);
                self.step_estimate(depth + 1, first, estimate);
            }
            Reading::Lookup {
                index,
                values,
                filter,
                joining,
                ids,
                looking,
            } => {
                self.plain(depth, format!("lookup {}", source_text(source)));
                let table = match source {
                    Source::Table(table, _) => Some(table),
                    Source::System(..) | Source::Derived(_) => None,
                };
                let mut text = Text::new(format!("index {}, for each outer row: ", name(index)));
                self.templates(&mut text, table, index, values, joining.as_ref(), scope);
                self.line(depth + 1, text);
                // Kept by its values (`docs/sql-new-reads-plan.md`, section 8): those of the
                // outer row its templates read.
                if looking.kept {
                    self.kept_by(values, joining.as_ref(), depth + 1, scope);
                }
                // Its outer rows a batch at a time (section 8).
                if looking.batch {
                    self.plain(depth + 1, "batched");
                }
                // A link of a chain of loops read in their keys' order
                // (`docs/sql-ordered-reads-plan.md`, section 7); sorted ids write nothing.
                match ids {
                    Ids::InIndexOrder => self.plain(depth + 1, "ids: index order"),
                    Ids::InReverseOrder => self.plain(depth + 1, "ids: reverse index order"),
                    Ids::Sorted | Ids::Any => {}
                }
                self.columns(source, Some(index), depth + 1);
                self.detail(depth + 1, "filter: ", filter.as_ref(), scope);
                self.detail(depth + 1, "joining: ", joining.as_ref(), scope);
                self.step_estimate(depth + 1, first, estimate);
            }
        }
    }

    /// A kept lookup's `kept by:` line (`docs/sql-new-reads-plan.md`, section 8): the values
    /// of the outer row `values`, its templates, read, joined by commas, each an outer column
    /// or an expression of `joining`, its step's.
    fn kept_by<'a>(
        &mut self,
        values: &'a [Template],
        joining: Option<&'a Bound>,
        depth: usize,
        scope: &'a Scope<'a>,
    ) {
        let mut items: Vec<Item<'a>> = Vec::new();
        let mut push = |item: Item<'a>| {
            if !items.is_empty() {
                items.push(Item::Str(", "));
            }
            items.push(item);
        };
        for template in values {
            let mut outer = |operand: &'a Operand| match operand {
                Operand::Outer(p) => push(Item::Column(*p, scope)),
                Operand::Known(known) => push(Item::Expr(known.bound(joining), 0, scope)),
                _ => {}
            };
            match &template.form {
                Form::Compare { value, .. } => push(Item::Column(*value, scope)),
                Form::Between { low, high, .. } => {
                    outer(low);
                    outer(high);
                }
                Form::In(list) => list.iter().for_each(|(o, _)| outer(o)),
                Form::Value { value, .. } | Form::Stem { pattern: value, .. } => outer(value),
                _ => {}
            }
        }
        let mut text = Text::new("kept by: ");
        self.run(&mut text, items);
        self.line(depth, text);
    }

    /// A compound (section 4): its tail over the result row, the `union` line, each arm
    /// a block of its own under it, and the result's names and types.
    fn union<'a>(
        &mut self,
        union: &'a Union,
        depth: usize,
        captures: &'a [Capture],
        around: Option<&'a Scope<'a>>,
    ) {
        let names: Vec<String> = union.output.iter().map(|o| name(&o.name)).collect();
        let result = Scope::new(names, captures, around);
        let d = self.tail(union.window, &union.order, depth, &result);
        let line = if union.once == 0 {
            "union all".to_string()
        } else {
            let mut line = format!("union, arms 1 to {} given once", union.once);
            let by: Vec<String> = (union.output.iter().zip(&union.by))
                .filter_map(|(output, collation)| {
                    let collation = collation.as_ref()?;
                    Some(format!("{}{}", name(&output.name), collate(collation)))
                })
                .collect();
            if !by.is_empty() {
                let _ = write!(line, " by {}", by.join(", "));
            }
            line
        };
        self.plain(d, line);
        for (i, arm) in union.arms.iter().enumerate() {
            self.plain(d + 1, format!("arm {}", i + 1));
            self.node(arm, d + 2, captures, around);
        }
        self.block_estimate(d + 1, union.estimate);
        // Under `EXISTS` a chain of `UNION ALL` makes no items: no output line, as a
        // query's under `EXISTS` has none (found by the review).
        let made = union.arms.iter().any(|arm| !arm.output().is_empty());
        if !union.output.is_empty() && made {
            let columns: Vec<String> = (union.output.iter())
                .map(|o| format!("{} {}", name(&o.name), type_name(o.ty)))
                .collect();
            self.plain(depth, format!("output: {}", columns.join(", ")));
        }
    }

    /// An `INSERT`: its rows, the first of `VALUES` or the query's block.
    fn insert(&mut self, table: &Target, rows: &Rows, depth: usize) {
        self.plain(depth, format!("insert into {}", name(table.0.name())));
        match rows {
            Rows::Values(rows) => {
                let count = if rows.len() == 1 { "row" } else { "rows" };
                self.plain(depth + 1, format!("values: {} {count}", rows.len()));
                let none = Scope::new(Vec::new(), &[], None);
                for row in rows.iter().take(VALUES_SHOWN) {
                    let mut text = Text::new("row: ");
                    for (i, value) in row.iter().enumerate() {
                        if i > 0 {
                            text.out.push_str(", ");
                        }
                        self.expr(&mut text, value, 0, &none);
                    }
                    self.line(depth + 1, text);
                }
            }
            Rows::Query { query, places } => {
                let columns: Vec<String> = (table.0.columns().iter().zip(places))
                    .map(|(column, place)| match place {
                        Some(p) => format!("{} = #{}", name(column.name()), p + 1),
                        None => format!("{} = NULL", name(column.name())),
                    })
                    .collect();
                self.plain(depth + 1, format!("columns: {}", columns.join(", ")));
                self.node(query, depth + 1, &[], None);
            }
        }
    }

    /// A made read's or a lookup's templates (section 6), as the conjuncts they came
    /// from, on the table's columns, joined by `AND`; those of constants as their ranges
    /// on the index of this stored name would be, a row bound cut to its columns.
    #[allow(clippy::too_many_arguments)]
    fn templates<'a>(
        &mut self,
        text: &mut Text<'a>,
        table: Option<&'a Table>,
        index: &str,
        values: &'a [Template],
        joining: Option<&'a Bound>,
        scope: &'a Scope<'a>,
    ) {
        let columns: Vec<String> = match table {
            Some(table) => table.columns().iter().map(|c| name(c.name())).collect(),
            None => Vec::new(),
        };
        let column = |c: usize| columns.get(c).cloned().unwrap_or_else(|| format!("#{c}"));
        // The table's column at each of the index's positions.
        let at: Vec<Option<usize>> = match table {
            Some(table) => (table.indexes().find(|i| i.name() == index))
                .map(|index| {
                    (index.columns().iter())
                        .map(|n| table.columns().iter().position(|c| c.name() == n))
                        .collect()
                })
                .unwrap_or_default(),
            None => Vec::new(),
        };
        // A row bound on the column `c` as the walk takes it (`plan/index.rs`, `walk`): its
        // key as far as the index's next columns are the row's, a key cut there included.
        let cut = |c: usize, bound: &RowBound| match at.iter().position(|p| *p == Some(c)) {
            Some(j) => {
                let run = 1
                    + (bound.rest.iter().zip(&at[j + 1..]))
                        .take_while(|(r, p)| Some(**r) == **p)
                        .count();
                if bound.key.len() > run {
                    (run, true)
                } else {
                    (bound.key.len(), bound.included)
                }
            }
            None => (bound.key.len(), bound.included),
        };
        for (i, template) in values.iter().enumerate() {
            if i > 0 {
                text.out.push_str(" AND ");
            }
            let col = column(template.column);
            let mut items: Vec<Item<'a>> = Vec::new();
            match &template.form {
                Form::Gives(gives) => items.push(Item::Text(gives_text(
                    &column,
                    &cut,
                    template.column,
                    gives,
                ))),
                Form::Compare { op, value, by } => {
                    items.push(Item::Text(format!("{col}{}", by_collate(by))));
                    items.push(Item::Str(op_text(*op)));
                    items.push(Item::Column(*value, scope));
                }
                Form::Between { low, high, by } => {
                    let shared = shared(by.iter());
                    match shared {
                        Some(c) => items.push(Item::Text(format!("{col}{}", collate(c)))),
                        None => items.push(Item::Text(col)),
                    }
                    items.push(Item::Str(" BETWEEN "));
                    operand(&mut items, low, joining, scope);
                    if shared.is_none() {
                        items.push(Item::Text(by_collate(&by[0])));
                    }
                    items.push(Item::Str(" AND "));
                    operand(&mut items, high, joining, scope);
                    if shared.is_none() {
                        items.push(Item::Text(by_collate(&by[1])));
                    }
                }
                Form::In(list) => {
                    let shared = shared(list.iter().map(|(_, by)| by));
                    match shared {
                        Some(c) => items.push(Item::Text(format!("{col}{}", collate(c)))),
                        None => items.push(Item::Text(col)),
                    }
                    items.push(Item::Str(" IN ("));
                    for (j, (value, by)) in list.iter().enumerate() {
                        if j > 0 {
                            items.push(Item::Str(", "));
                        }
                        operand(&mut items, value, joining, scope);
                        if shared.is_none() {
                            items.push(Item::Text(by_collate(by)));
                        }
                    }
                    items.push(Item::Str(")"));
                }
                Form::Value { op, value, by } => {
                    items.push(Item::Text(format!("{col}{}", by_collate(by))));
                    items.push(Item::Str(op_text(*op)));
                    operand(&mut items, value, joining, scope);
                }
                // A stem of a pattern known from the outer row (`docs/sql-new-reads-plan.md`,
                // section 8): the `LIKE` as written.
                Form::Stem {
                    pattern, escape, ..
                } => {
                    items.push(Item::Text(format!("{col} LIKE ")));
                    operand(&mut items, pattern, joining, scope);
                    if let Some(escape) = escape {
                        let escape = literal(&Value::Text(escape.clone()));
                        items.push(Item::Text(format!(" ESCAPE {escape}")));
                    }
                }
                Form::Set { subquery, by } => {
                    items.push(Item::Text(format!("{col}{} IN ", by_collate(by))));
                    items.push(Item::Subquery(subquery, scope, None));
                }
                Form::RowSet {
                    columns: row,
                    subquery,
                    by,
                } => {
                    let row: Vec<String> = (row.iter().zip(by))
                        .map(|(c, by)| format!("{}{}", column(*c), by_collate(by)))
                        .collect();
                    items.push(Item::Text(format!("({}) IN ", row.join(", "))));
                    items.push(Item::Subquery(subquery, scope, None));
                }
                Form::Quantified {
                    subquery,
                    op,
                    all,
                    by,
                } => {
                    let quantifier = if *all { "ALL " } else { "ANY " };
                    items.push(Item::Text(format!(
                        "{col}{}{}{quantifier}",
                        by_collate(by),
                        op_text(*op)
                    )));
                    items.push(Item::Subquery(subquery, scope, None));
                }
            }
            self.run(text, items);
        }
    }

    /// Writes `bound` into `text`, in parentheses if `power` is above its own.
    fn expr<'a>(&mut self, text: &mut Text<'a>, bound: &'a Bound, power: u8, scope: &'a Scope<'a>) {
        self.run(text, vec![Item::Expr(bound, power, scope)]);
    }

    /// Writes `items` into `text` in order: the loop over the writer's own list, which
    /// takes each form's pieces in place of a call for it.
    ///
    /// A captured alias is written as its expression at each naming (section 5); inside
    /// that expression, an alias it captures in turn is written whole the first time and
    /// `outer(...)` after, each known by its scope and number. Otherwise an alias whose
    /// value names, several times, an alias of a query further out would be written as
    /// many times as the namings multiplied through the levels (found by the review).
    fn run<'a>(&mut self, text: &mut Text<'a>, items: Vec<Item<'a>>) {
        let mut stack: Vec<Item<'a>> = items.into_iter().rev().collect();
        // The captured aliases whose expressions are being written, and those written
        // inside the outermost one so far.
        let mut aliases = 0usize;
        let mut written: Vec<(*const Scope<'a>, usize)> = Vec::new();
        while let Some(item) = stack.pop() {
            match item {
                Item::Str(s) => text.out.push_str(s),
                Item::AliasEnd => {
                    aliases -= 1;
                    if aliases == 0 {
                        written.clear();
                    }
                }
                Item::Text(s) => text.out.push_str(&s),
                Item::Column(c, scope) => match scope.names.get(c) {
                    Some(name) => text.out.push_str(name),
                    None => match scope.group {
                        Some((aggregates, base)) if c - scope.names.len() < aggregates.len() => {
                            let items = call(&aggregates[c - scope.names.len()], base);
                            stack.extend(items.into_iter().rev());
                        }
                        _ => {
                            let _ = write!(text.out, "#{c}");
                        }
                    },
                },
                Item::Captured(k, scope) => match (scope.captures.get(k), scope.around) {
                    (Some(Capture::Alias(value)), Some(around)) => {
                        let key = (scope as *const Scope<'a>, k);
                        if aliases > 0 && written.contains(&key) {
                            text.out.push_str("outer(...)");
                            continue;
                        }
                        written.push(key);
                        aliases += 1;
                        stack.push(Item::AliasEnd);
                        stack.push(Item::Str(")"));
                        stack.push(Item::Expr(value, 0, around));
                        text.out.push_str("outer(");
                    }
                    (Some(capture), Some(around)) => {
                        let inner = match capture {
                            Capture::Column(c) => Item::Column(*c, around),
                            Capture::Outer(j) => Item::Captured(*j, around),
                            Capture::Alias(_) => unreachable!("taken above"),
                        };
                        stack.push(Item::Str(")"));
                        stack.push(inner);
                        text.out.push_str("outer(");
                    }
                    _ => {
                        let _ = write!(text.out, "outer(#{k})");
                    }
                },
                Item::Subquery(subquery, scope, column) => {
                    let _ = write!(text.out, "(subquery {})", subquery.id);
                    if let Some(column) = column {
                        let _ = write!(text.out, ".{}", column + 1);
                    }
                    if self.written.insert(subquery.id) {
                        text.first.push((subquery, scope));
                    }
                }
                Item::Expr(bound, power, scope) => {
                    let paren = level(bound) < power;
                    if paren {
                        text.out.push('(');
                    }
                    let mut pieces = Vec::new();
                    form(&mut pieces, bound, scope);
                    if paren {
                        pieces.push(Item::Str(")"));
                    }
                    stack.extend(pieces.into_iter().rev());
                }
            }
        }
    }
}

/// The pieces of `bound`'s own form, in order, its operands left to the loop.
fn form<'a>(pieces: &mut Vec<Item<'a>>, bound: &'a Bound, scope: &'a Scope<'a>) {
    use Item::{Expr, Str, Text};
    match bound {
        Bound::Const(value) => pieces.push(Text(literal(value))),
        Bound::Column(c) => pieces.push(Item::Column(*c, scope)),
        Bound::Not(operand) => {
            pieces.push(Str("NOT "));
            pieces.push(Expr(operand, NOT, scope));
        }
        Bound::Negate { operand, .. } => {
            // `--` starts a comment.
            pieces.push(Str(if starts_with_minus(operand) {
                "- "
            } else {
                "-"
            }));
            pieces.push(Expr(operand, NEGATE, scope));
        }
        Bound::Logical { op, operands } => {
            let (between, power) = match op {
                LogicalOp::And => (" AND ", AND),
                LogicalOp::Or => (" OR ", OR),
            };
            for (i, operand) in operands.iter().enumerate() {
                if i > 0 {
                    pieces.push(Str(between));
                }
                pieces.push(Expr(operand, power, scope));
            }
        }
        Bound::Compare {
            op,
            left,
            right,
            by,
            ..
        } => {
            compared(pieces, left, power_of(*op), by, scope);
            pieces.push(Str(op_text(*op)));
            pieces.push(Expr(right, power_of(*op) + 1, scope));
        }
        Bound::Between {
            operand,
            low,
            high,
            negated,
            by,
            ..
        } => {
            let shared = shared(by.iter());
            match shared {
                Some(c) => {
                    pieces.push(Expr(operand, COLLATE, scope));
                    pieces.push(Text(collate(c)));
                }
                None => pieces.push(Expr(operand, EQUALITY, scope)),
            }
            pieces.push(Str(if *negated {
                " NOT BETWEEN "
            } else {
                " BETWEEN "
            }));
            match shared {
                Some(_) => pieces.push(Expr(low, BETWEEN_LOW, scope)),
                None => compared(pieces, low, BETWEEN_LOW, &by[0], scope),
            }
            pieces.push(Str(" AND "));
            match shared {
                Some(_) => pieces.push(Expr(high, EQUALITY_OPERAND, scope)),
                None => compared(pieces, high, EQUALITY_OPERAND, &by[1], scope),
            }
        }
        Bound::In {
            operand,
            list,
            negated,
            ..
        } => {
            let shared = shared(list.iter().map(|(_, by)| by));
            match shared {
                Some(c) => {
                    pieces.push(Expr(operand, COLLATE, scope));
                    pieces.push(Text(collate(c)));
                }
                None => pieces.push(Expr(operand, EQUALITY, scope)),
            }
            pieces.push(Str(if *negated { " NOT IN (" } else { " IN (" }));
            for (i, (element, by)) in list.iter().enumerate() {
                if i > 0 {
                    pieces.push(Str(", "));
                }
                match shared {
                    Some(_) => pieces.push(Expr(element, 0, scope)),
                    None => compared(pieces, element, 0, by, scope),
                }
            }
            pieces.push(Str(")"));
        }
        Bound::IsNull { operand, negated } => {
            pieces.push(Expr(operand, EQUALITY, scope));
            pieces.push(Str(if *negated { " IS NOT NULL" } else { " IS NULL" }));
        }
        Bound::IsBoolean {
            operand,
            value,
            negated,
        } => {
            pieces.push(Expr(operand, EQUALITY, scope));
            pieces.push(Str(match (negated, value) {
                (false, true) => " IS TRUE",
                (false, false) => " IS FALSE",
                (true, true) => " IS NOT TRUE",
                (true, false) => " IS NOT FALSE",
            }));
        }
        Bound::Arithmetic {
            op, left, right, ..
        } => {
            let (text, power) = match op {
                ArithmeticOp::Add => (" + ", ADD),
                ArithmeticOp::Subtract => (" - ", ADD),
                ArithmeticOp::Multiply => (" * ", MULTIPLY),
                ArithmeticOp::Divide => (" / ", MULTIPLY),
            };
            pieces.push(Expr(left, power, scope));
            pieces.push(Str(text));
            pieces.push(Expr(right, power + 1, scope));
        }
        Bound::Cast { operand, to, .. } => {
            pieces.push(Str("CAST("));
            pieces.push(Expr(operand, 0, scope));
            pieces.push(Text(format!(" AS {})", type_name(Some(*to)))));
        }
        Bound::Call {
            function, args, by, ..
        } => {
            pieces.push(Text(format!("{}(", function_name(*function))));
            for (i, arg) in args.iter().enumerate() {
                if i > 0 {
                    pieces.push(Str(", "));
                }
                match by {
                    // `nullif`'s collation, on its second argument: on its first, it
                    // would be the collation, and for an untyped NULL the type, of what
                    // `nullif` gives.
                    Some(by) if i == 1 => compared(pieces, arg, 0, by, scope),
                    _ => pieces.push(Expr(arg, 0, scope)),
                }
            }
            pieces.push(Str(")"));
        }
        Bound::Like {
            value,
            pattern,
            negated,
            collation,
            ..
        } => {
            pieces.push(Expr(value, EQUALITY, scope));
            pieces.push(Str(if *negated { " NOT LIKE " } else { " LIKE " }));
            match &**pattern {
                Pattern::Read(parts) => pieces.push(Text(read_pattern(parts, collation))),
                Pattern::Operands { pattern, escape } => {
                    pieces.push(Expr(pattern, COLLATE, scope));
                    pieces.push(Text(collate(collation)));
                    if let Some(escape) = escape {
                        pieces.push(Str(" ESCAPE "));
                        pieces.push(Expr(escape, EQUALITY_OPERAND, scope));
                    }
                }
            }
        }
        Bound::Outer(k) => pieces.push(Item::Captured(*k, scope)),
        Bound::Scalar(subquery) => pieces.push(Item::Subquery(subquery, scope, None)),
        Bound::Exists(subquery) => {
            pieces.push(Str("EXISTS "));
            pieces.push(Item::Subquery(subquery, scope, None));
        }
        Bound::InSubquery {
            operand,
            subquery,
            by,
            negated,
            ..
        } => {
            compared(pieces, operand, EQUALITY, by, scope);
            pieces.push(Str(if *negated { " NOT IN " } else { " IN " }));
            pieces.push(Item::Subquery(subquery, scope, None));
        }
        Bound::Quantified { operand, rest } => {
            compared(pieces, operand, power_of(rest.op), &rest.by, scope);
            pieces.push(Str(op_text(rest.op)));
            pieces.push(Str(if rest.all { "ALL " } else { "ANY " }));
            pieces.push(Item::Subquery(&rest.subquery, scope, None));
        }
        Bound::Row(row) => row_form(pieces, row, scope),
    }
}

/// The pieces of a form over row values (`docs/sql-row-values-plan.md`): each pair's
/// collation on its left element, or on the operand's element where every element of
/// its position shares it.
fn row_form<'a>(pieces: &mut Vec<Item<'a>>, row: &'a RowForm, scope: &'a Scope<'a>) {
    use Item::{Str, Text};
    match row {
        RowForm::Compare {
            op,
            left,
            right,
            by,
            ..
        } => {
            row_of(pieces, left, |i| by.get(i), scope);
            pieces.push(Str(op_text(*op)));
            row_of(pieces, right, |_| None, scope);
        }
        RowForm::Between {
            operand,
            low,
            high,
            negated,
            ..
        } => {
            let shared: Vec<Option<&String>> = (0..operand.len())
                .map(|j| {
                    let pair = [low.get(j).map(|(_, by)| by), high.get(j).map(|(_, by)| by)];
                    shared(pair.into_iter().flatten())
                })
                .collect();
            row_shared(pieces, operand, &shared, scope);
            pieces.push(Str(if *negated {
                " NOT BETWEEN "
            } else {
                " BETWEEN "
            }));
            row_pairs(pieces, low, &shared, scope);
            pieces.push(Str(" AND "));
            row_pairs(pieces, high, &shared, scope);
        }
        RowForm::In {
            operand,
            list,
            negated,
            ..
        } => {
            let shared: Vec<Option<&String>> = (0..operand.len())
                .map(|j| shared(list.iter().filter_map(|row| row.get(j).map(|(_, by)| by))))
                .collect();
            row_shared(pieces, operand, &shared, scope);
            pieces.push(Str(if *negated { " NOT IN (" } else { " IN (" }));
            for (i, row) in list.iter().enumerate() {
                if i > 0 {
                    pieces.push(Str(", "));
                }
                row_pairs(pieces, row, &shared, scope);
            }
            pieces.push(Str(")"));
        }
        RowForm::InSubquery {
            operand,
            subquery,
            by,
            negated,
            ..
        } => {
            row_of(pieces, operand, |i| by.get(i), scope);
            pieces.push(Str(if *negated { " NOT IN " } else { " IN " }));
            pieces.push(Item::Subquery(subquery, scope, None));
        }
        RowForm::Quantified {
            operand,
            op,
            all,
            subquery,
            by,
            ..
        } => {
            row_of(pieces, operand, |i| by.get(i), scope);
            pieces.push(Str(op_text(*op)));
            pieces.push(Text((if *all { "ALL " } else { "ANY " }).to_string()));
            pieces.push(Item::Subquery(subquery, scope, None));
        }
        RowForm::Element(element) => {
            pieces.push(Item::Subquery(
                &element.subquery,
                scope,
                Some(element.column),
            ));
        }
    }
}

/// `(e1, e2, ...)`, each element with the collation `by` gives its position.
fn row_of<'a, 'b>(
    pieces: &mut Vec<Item<'a>>,
    row: &'a [Bound],
    by: impl Fn(usize) -> Option<&'b By>,
    scope: &'a Scope<'a>,
) {
    pieces.push(Item::Str("("));
    for (i, element) in row.iter().enumerate() {
        if i > 0 {
            pieces.push(Item::Str(", "));
        }
        match by(i) {
            Some(by) => compared(pieces, element, 0, by, scope),
            None => pieces.push(Item::Expr(element, 0, scope)),
        }
    }
    pieces.push(Item::Str(")"));
}

/// The operand row of a row `BETWEEN` or `IN`: an element with the collation its
/// position's elements share.
fn row_shared<'a>(
    pieces: &mut Vec<Item<'a>>,
    row: &'a [Bound],
    shared: &[Option<&String>],
    scope: &'a Scope<'a>,
) {
    pieces.push(Item::Str("("));
    for (i, element) in row.iter().enumerate() {
        if i > 0 {
            pieces.push(Item::Str(", "));
        }
        match shared.get(i).copied().flatten() {
            Some(c) => {
                pieces.push(Item::Expr(element, COLLATE, scope));
                pieces.push(Item::Text(collate(c)));
            }
            None => pieces.push(Item::Expr(element, 0, scope)),
        }
    }
    pieces.push(Item::Str(")"));
}

/// A row of a row `BETWEEN`'s bounds or an `IN`'s list: an element with its own
/// collation where its position's elements do not share one.
fn row_pairs<'a>(
    pieces: &mut Vec<Item<'a>>,
    row: &'a [(Bound, By)],
    shared: &[Option<&String>],
    scope: &'a Scope<'a>,
) {
    pieces.push(Item::Str("("));
    for (i, (element, by)) in row.iter().enumerate() {
        if i > 0 {
            pieces.push(Item::Str(", "));
        }
        match shared.get(i).copied().flatten() {
            Some(_) => pieces.push(Item::Expr(element, 0, scope)),
            None => compared(pieces, element, 0, by, scope),
        }
    }
    pieces.push(Item::Str(")"));
}

/// An operand compared by `by`: with `COLLATE <c>` after it for TEXT, else at `power`.
fn compared<'a>(
    pieces: &mut Vec<Item<'a>>,
    operand: &'a Bound,
    power: u8,
    by: &By,
    scope: &'a Scope<'a>,
) {
    match by {
        By::Index(Some(collation)) => {
            pieces.push(Item::Expr(operand, COLLATE, scope));
            pieces.push(Item::Text(collate(collation)));
        }
        By::Index(None) | By::Numbers => pieces.push(Item::Expr(operand, power, scope)),
    }
}

/// The collation every one of `bys` compares TEXT by, if they are at least one and all
/// of one.
fn shared<'b>(mut bys: impl Iterator<Item = &'b By>) -> Option<&'b String> {
    let first = match bys.next()? {
        By::Index(Some(collation)) => collation,
        _ => return None,
    };
    bys.all(|by| matches!(by, By::Index(Some(c)) if c == first))
        .then_some(first)
}

/// A template's operand: a constant, an outer column by its name in the joined row, a
/// captured value, a scalar subquery, or a value known from the outer row, an expression of
/// the step's `joining` or its own (`docs/sql-new-reads-plan.md`, section 8).
fn operand<'a>(
    items: &mut Vec<Item<'a>>,
    operand: &'a Operand,
    joining: Option<&'a Bound>,
    scope: &'a Scope<'a>,
) {
    match operand {
        Operand::Const(value) => items.push(Item::Text(literal(value))),
        Operand::Outer(position) => items.push(Item::Column(*position, scope)),
        Operand::Captured(k) => items.push(Item::Captured(*k, scope)),
        Operand::Scalar(subquery) => items.push(Item::Subquery(subquery, scope, None)),
        Operand::Known(known) => {
            items.push(Item::Expr(known.bound(joining), EQUALITY_OPERAND, scope))
        }
    }
}

/// An aggregate's call, its argument in `base`, the scope of the row it reads:
/// `count(*)`, `sum(o.total)`, `count(DISTINCT a)`, `min(name COLLATE nocase)`.
fn call<'a>(aggregate: &'a Aggregate, base: &'a Scope<'a>) -> Vec<Item<'a>> {
    let mut items = vec![Item::Text(format!(
        "{}(",
        aggregate_name(aggregate.function)
    ))];
    match &aggregate.arg {
        None => items.push(Item::Str("*")),
        Some(arg) => {
            if aggregate.distinct {
                items.push(Item::Str("DISTINCT "));
            }
            let compares = aggregate.distinct
                || matches!(aggregate.function, AggregateFn::Min | AggregateFn::Max);
            match &aggregate.collation {
                Some(collation) if compares => {
                    items.push(Item::Expr(arg, COLLATE, base));
                    items.push(Item::Text(collate(collation)));
                }
                _ => items.push(Item::Expr(arg, 0, base)),
            }
        }
    }
    items.push(Item::Str(")"));
    items
}

/// The power of `bound`'s own form: what binds it, written bare.
fn level(bound: &Bound) -> u8 {
    match bound {
        Bound::Const(value) if is_negative(value) => NEGATE,
        Bound::Const(_)
        | Bound::Column(_)
        | Bound::Outer(_)
        | Bound::Scalar(_)
        | Bound::Exists(_)
        | Bound::Cast { .. }
        | Bound::Call { .. } => ATOM,
        Bound::Not(_) => NOT,
        Bound::Negate { .. } => NEGATE,
        Bound::Logical {
            op: LogicalOp::And, ..
        } => AND,
        Bound::Logical {
            op: LogicalOp::Or, ..
        } => OR,
        Bound::Compare { op, .. } => power_of(*op),
        Bound::Quantified { rest, .. } => power_of(rest.op),
        Bound::Between { .. }
        | Bound::In { .. }
        | Bound::IsNull { .. }
        | Bound::IsBoolean { .. }
        | Bound::Like { .. }
        | Bound::InSubquery { .. } => EQUALITY,
        Bound::Arithmetic { op, .. } => match op {
            ArithmeticOp::Add | ArithmeticOp::Subtract => ADD,
            ArithmeticOp::Multiply | ArithmeticOp::Divide => MULTIPLY,
        },
        Bound::Row(row) => match &**row {
            RowForm::Compare { op, .. } | RowForm::Quantified { op, .. } => power_of(*op),
            RowForm::Between { .. } | RowForm::In { .. } | RowForm::InSubquery { .. } => EQUALITY,
            RowForm::Element(_) => ATOM,
        },
    }
}

/// Whether `bound` is written starting with `-`: a negation, or a negative number.
fn starts_with_minus(bound: &Bound) -> bool {
    match bound {
        Bound::Negate { .. } => true,
        Bound::Const(value) => is_negative(value),
        _ => false,
    }
}

/// Whether a number is written with a `-`.
fn is_negative(value: &Value) -> bool {
    match value {
        Value::Integer(i) => *i < 0,
        Value::Real(r) => r.is_sign_negative(),
        _ => false,
    }
}

/// A comparison's power, its left operand's: `=` and `<>` below the four others.
fn power_of(op: CompareOp) -> u8 {
    match op {
        CompareOp::Eq | CompareOp::NotEq => EQUALITY,
        CompareOp::Lt | CompareOp::LtEq | CompareOp::Gt | CompareOp::GtEq => ORDERING,
    }
}

fn op_text(op: CompareOp) -> &'static str {
    match op {
        CompareOp::Eq => " = ",
        CompareOp::NotEq => " <> ",
        CompareOp::Lt => " < ",
        CompareOp::LtEq => " <= ",
        CompareOp::Gt => " > ",
        CompareOp::GtEq => " >= ",
    }
}

/// ` COLLATE <c>`.
fn collate(collation: &str) -> String {
    format!(" COLLATE {}", name(collation))
}

/// ` COLLATE <c>` for a comparison of TEXT, else nothing.
fn by_collate(by: &By) -> String {
    match by {
        By::Index(Some(collation)) => collate(collation),
        By::Index(None) | By::Numbers => String::new(),
    }
}

/// A name as the dialect reads it: bare if an ASCII letter or `_` and then ASCII letters,
/// digits and `_`, else in double quotes, `""` for a quote. A reserved word is written
/// bare. A control character is written `\u{..}`, as in a TEXT literal, so that a line
/// holds no line break: such a name does not read back.
fn name(name: &str) -> String {
    let mut chars = name.chars();
    let bare = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    if bare {
        return name.to_string();
    }
    let mut out = String::from("\"");
    for c in name.chars() {
        match c {
            '"' => out.push_str("\"\""),
            c if c.is_control() => {
                let _ = write!(out, "\\u{{{:x}}}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Names, each as [`name`] writes it, joined by `, `.
fn names(names: &[String]) -> String {
    names.iter().map(|n| name(n)).collect::<Vec<_>>().join(", ")
}

fn type_name(ty: Option<Type>) -> &'static str {
    match ty {
        None => "NULL",
        Some(Type::Integer) => "INTEGER",
        Some(Type::Real) => "REAL",
        Some(Type::Text) => "TEXT",
        Some(Type::Blob) => "BLOB",
        Some(Type::Boolean) => "BOOLEAN",
    }
}

fn function_name(function: Function) -> &'static str {
    (FUNCTIONS.iter())
        .find(|(_, named)| *named == Named::Scalar(function))
        .map_or("?", |(name, _)| name)
}

fn aggregate_name(function: AggregateFn) -> &'static str {
    (FUNCTIONS.iter())
        .find(|(_, named)| *named == Named::Aggregate(function))
        .map_or("?", |(name, _)| name)
}

/// A column of `CREATE TABLE` or of `ALTER TABLE ... ADD`: its name, its type, `NOT
/// NULL`, its collation.
fn column_text(column: &Column) -> String {
    let mut text = format!("{} {}", name(column.name()), type_name(Some(column.ty())));
    if !column.is_nullable() {
        text.push_str(" NOT NULL");
    }
    if let Some(collation) = column.collation() {
        text.push_str(&collate(collation));
    }
    text
}

/// A source as a read's line names it: its stored name, `system.<name>` or `(subquery
/// <n>)`, and its alias.
fn source_text(source: &Source) -> String {
    let (text, alias) = match source {
        Source::Table(table, alias) => (name(table.name()), alias.alias()),
        Source::System(table, alias) => {
            (format!("system.{}", name(table.name())), alias.as_deref())
        }
        Source::Derived(derived) => (
            format!("(subquery {})", derived.id),
            Some(derived.name.as_str()),
        ),
    };
    match alias {
        Some(alias) => format!("{text} AS {}", name(alias)),
        None => text,
    }
}

/// The scope's names of one source's row: each column bare.
/// How many keys a read of one source in an index's order holds, where the weighing gave it
/// a fallback (`docs/sql-ordered-reads-plan.md`, section 8).
fn first_held(access: &Access) -> Option<usize> {
    match access {
        Access::Index {
            ids: Ids::InIndexOrder | Ids::InReverseOrder,
            then: Some(then),
            ..
        } => Some(then.held),
        _ => None,
    }
}

fn one_source(source: &Source) -> Vec<String> {
    source.columns().iter().map(|c| name(c.name())).collect()
}

/// The scope's names of a joined row, the sources' columns side by side in the order
/// written: `<source>.<column>`, the source by its alias, else its name, found by each
/// step's `start`.
fn joined(steps: &[Step]) -> Vec<String> {
    let mut sources: Vec<&Step> = steps.iter().collect();
    sources.sort_by_key(|step| step.start);
    let mut names = Vec::new();
    for step in sources {
        let goes_by = match &step.source {
            Source::Table(table, alias) => alias.alias().unwrap_or(table.name()),
            Source::System(table, alias) => alias.as_deref().unwrap_or(table.name()),
            Source::Derived(derived) => &derived.name,
        };
        names.resize(step.start, String::new());
        for column in step.source.columns() {
            names.push(format!("{}.{}", name(goes_by), name(column.name())));
        }
    }
    names
}

/// The one index `access` reads its rows through, which may read it alone
/// (`docs/sql-new-reads-plan.md`, section 14): `None` for a scan, a merged read and a skip.
fn index_of(access: &Access) -> Option<&str> {
    match access {
        Access::Index { index, .. } | Access::Made { index, .. } => Some(index),
        Access::Scan | Access::Merged(_) | Access::Skipped(_) => None,
    }
}

/// The names of the columns of the index of this stored name, among `table`'s.
fn index_columns(table: Option<&Table>, index: &str) -> Vec<String> {
    let found: Option<&Index> = table.and_then(|t| t.indexes().find(|i| i.name() == index));
    found.map_or_else(Vec::new, |index| {
        index.columns().iter().map(|c| name(c)).collect()
    })
}

/// An index's ranges (section 6), as conditions on its columns: one range's joined by
/// `AND`, several ranges by ` OR `, each in parentheses if it has an `AND`; `nothing` for
/// no range, `all` for the whole index.
fn ranges(columns: &[String], ranges: &[Range]) -> String {
    if ranges.is_empty() {
        return "nothing".to_string();
    }
    let several = ranges.len() > 1;
    let texts: Vec<String> = (ranges.iter())
        .map(|range| {
            let conditions = range_conditions(columns, range);
            if conditions.is_empty() {
                "all".to_string()
            } else if several && conditions.len() > 1 {
                format!("({})", conditions.join(" AND "))
            } else {
                conditions.join(" AND ")
            }
        })
        .collect();
    texts.join(" OR ")
}

/// A range's conditions: the columns on which both keys hold one value, each `= v` (`IS
/// NULL` for NULL); then each key's rest, a bound on the next column or, for a key that
/// goes on past it, a row of the columns from there. A key the shared values cover whole
/// that excludes its place gives its last value as a bound.
fn range_conditions(columns: &[String], range: &Range) -> Vec<String> {
    let column = |i: usize| columns.get(i).cloned().unwrap_or_else(|| format!("#{i}"));
    let side = |edge: &Edge<Vec<Value>>| match edge {
        Edge::Included(key) => Some((key.clone(), true)),
        Edge::Excluded(key) => Some((key.clone(), false)),
        Edge::Unbounded => None,
    };
    let (lower, upper) = (side(&range.from), side(&range.to));
    let mut shared = match (&lower, &upper) {
        (Some((lo, _)), Some((hi, _))) => lo.iter().zip(hi).take_while(|(a, b)| a == b).count(),
        _ => 0,
    };
    for (key, included) in [&lower, &upper].into_iter().flatten() {
        if !included && key.len() <= shared {
            shared = key.len().saturating_sub(1);
        }
    }
    let mut conditions = Vec::new();
    if let Some((key, _)) = &lower {
        for (i, value) in key.iter().enumerate().take(shared) {
            conditions.push(match value {
                Value::Null => format!("{} IS NULL", column(i)),
                value => format!("{} = {}", column(i), literal(value)),
            });
        }
    }
    let bounds = [(&lower, " >= ", " > "), (&upper, " <= ", " < ")];
    for (key, included_op, excluded_op) in bounds {
        let Some((key, included)) = key else {
            continue;
        };
        if key.len() <= shared {
            continue;
        }
        let op = if *included { included_op } else { excluded_op };
        let rest = &key[shared..];
        conditions.push(if rest.len() == 1 {
            format!("{}{op}{}", column(shared), literal(&rest[0]))
        } else {
            let cols: Vec<String> = (shared..key.len()).map(column).collect();
            let values: Vec<String> = rest.iter().map(literal).collect();
            format!("({}){op}({})", cols.join(", "), values.join(", "))
        });
    }
    conditions
}

/// A template's `Gives` on the table's column `c`, as its range would be written: the
/// columns named by `column`, a row bound's key and whether it is included as `cut` gives
/// them for the index.
fn gives_text(
    column: &dyn Fn(usize) -> String,
    cut: &dyn Fn(usize, &RowBound) -> (usize, bool),
    c: usize,
    gives: &Gives,
) -> String {
    let col = column(c);
    let limit = |limit: &Limit, lower: bool| {
        let op = match (lower, limit.included) {
            (true, true) => " >= ",
            (true, false) => " > ",
            (false, true) => " <= ",
            (false, false) => " < ",
        };
        format!("{col}{op}{}", literal(&limit.value))
    };
    let row = |bound: &RowBound| {
        let (len, included) = cut(c, bound);
        let op = match (bound.lower, included) {
            (true, true) => " >= ",
            (true, false) => " > ",
            (false, true) => " <= ",
            (false, false) => " < ",
        };
        let cols: Vec<String> = std::iter::once(c)
            .chain(bound.rest.iter().copied())
            .take(len)
            .map(column)
            .collect();
        let values: Vec<String> = bound.key[..len].iter().map(literal).collect();
        if values.len() == 1 {
            format!("{}{op}{}", cols[0], values[0])
        } else {
            format!("({}){op}({})", cols.join(", "), values.join(", "))
        }
    };
    match gives {
        Gives::Points(points) => match points.as_slice() {
            [Value::Null] => format!("{col} IS NULL"),
            [point] => format!("{col} = {}", literal(point)),
            points => {
                let values: Vec<String> = points.iter().map(literal).collect();
                format!("{col} IN ({})", values.join(", "))
            }
        },
        Gives::Lower(lower) => limit(lower, true),
        Gives::Upper(upper) => limit(upper, false),
        Gives::Both(lower, upper) => format!("{} AND {}", limit(lower, true), limit(upper, false)),
        Gives::Row(bound) => row(bound),
        Gives::RowBetween(bounds) => format!("{} AND {}", row(&bounds[0]), row(&bounds[1])),
        Gives::RowPoints(points) => {
            let cols: Vec<String> = points.columns.iter().map(|c| column(*c)).collect();
            let rows: Vec<String> = (points.rows.iter())
                .map(|row| {
                    let values: Vec<String> = row.iter().map(literal).collect();
                    format!("({})", values.join(", "))
                })
                .collect();
            format!("({}) IN ({})", cols.join(", "), rows.join(", "))
        }
    }
}

/// A pattern read when the plan was made, written back as a TEXT literal with its
/// collation: with `\` its escape where a literal is `%`, `_` or `\`.
fn read_pattern(parts: &[Part], collation: &str) -> String {
    let escaped = (parts.iter()).any(|part| matches!(part, Part::Literal('%' | '_' | '\\')));
    let mut pattern = String::new();
    for part in parts {
        match part {
            Part::Any => pattern.push('%'),
            Part::One => pattern.push('_'),
            Part::Literal(c @ ('%' | '_' | '\\')) if escaped => {
                pattern.push('\\');
                pattern.push(*c);
            }
            Part::Literal(c) => pattern.push(*c),
        }
    }
    let mut text = format!("{}{}", text_literal(&pattern), collate(collation));
    if escaped {
        text.push_str(" ESCAPE '\\'");
    }
    text
}

/// A value as a literal (section 5): `NULL`, `5`, `-5`, `1.0` (a REAL by `{:?}`; `NaN`,
/// `-NaN`, `inf`, `-inf`), `TRUE`, `'it''s'`, `x'0aff'`.
fn literal(value: &Value) -> String {
    match value {
        Value::Null => "NULL".to_string(),
        Value::Integer(i) => i.to_string(),
        Value::Real(r) if r.is_nan() && r.is_sign_negative() => "-NaN".to_string(),
        Value::Real(r) => format!("{r:?}"),
        Value::Boolean(true) => "TRUE".to_string(),
        Value::Boolean(false) => "FALSE".to_string(),
        Value::Text(text) => text_literal(text),
        Value::Blob(bytes) => {
            let mut text = String::from("x'");
            for byte in bytes.iter().take(CUT) {
                let _ = write!(text, "{byte:02x}");
            }
            text.push('\'');
            if bytes.len() > CUT {
                text.push_str("...");
            }
            text
        }
        Value::Stored(blob) => format!("an upload of {} bytes", blob.len()),
    }
}

/// A number of an `estimate:` line: a whole number, rounded up, with no separator, no
/// more than `estimate::MOST`. A NaN or an infinity there is a fault of the estimate,
/// which a debug build, and so every test that writes a plan's text, refuses (found by the
/// review of the build: written as it was, a NaN came out `0`); every number is refused
/// so where it is made (`estimate::sound`), and this is the last place.
fn number(value: f64) -> String {
    debug_assert!(
        value.is_finite() && value >= 0.0,
        "an estimate's number: {value}"
    );
    format!("{}", value.ceil() as u64)
}

/// A TEXT literal: in single quotes, a quote doubled, a control character written
/// `\u{..}`, cut after [`CUT`] characters and followed by `...`.
fn text_literal(text: &str) -> String {
    let mut out = String::from("'");
    let mut cut = false;
    for (i, c) in text.chars().enumerate() {
        if i == CUT {
            cut = true;
            break;
        }
        match c {
            '\'' => out.push_str("''"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{{{:x}}}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('\'');
    if cut {
        out.push_str("...");
    }
    out
}
