//! The planner (`docs/sql-layer-plan.md`, section 5): a function a statement,
//! dispatched from one `match`. It reads the transaction's tree, resolves every name to
//! its stored spelling, binds and types every expression, refuses what cannot run, and
//! edits nothing.
//!
//! **Adding a statement**: an arm in [`plan`]'s `match` that is one call, a function of
//! its own, a [`Node`] variant, and an arm in the executor. Its parameters are bound
//! through `Params::value`, with the statement's `Uses`; a value it does not use is
//! refused after it is planned. Its lines in `explain.rs` (`docs/sql-explain-plan.md`,
//! section 4), so that `EXPLAIN` and a plan's `Display` form write it, and its file in
//! `sqltests/explain/`.
//!
//! **`EXPLAIN`** is seen through in [`plan_with`]: the statement inside is planned as it
//! is alone, and the [`Plan`] marked, so that the executor gives its text.

pub(super) mod block;
pub(super) mod choose;
pub(super) mod conditions;
pub(super) mod estimate;
pub(super) mod from;
mod group;
pub(super) mod index;
pub(super) mod join;
pub(super) mod known;
mod merged;
pub(super) mod numbers;
pub(in crate::sql) mod order;
pub(in crate::sql) mod ordering;
mod proofs;
pub(super) mod query;
mod schema;
pub(super) mod sub;
pub(super) mod union;
mod write;

use std::fmt;
use std::ops;

use sqlparse::Span;
use sqlparse::ast::{Query, Statement};

use super::expr::Bound;
use super::expr::aggregate::Aggregate;
use super::expr::bind::{Around, Enclosing, Origin, Plans};
use super::system::SystemTable;
use super::{Error, Params};
use crate::engine::Connector;
use crate::model::tables::{Column, Index, Statistics, Table, Tx, Type, Value};
use estimate::{Estimate, Note, Stepped};
use index::Template;

/// What [`execute`](super::execute) runs for a statement in one transaction: every
/// name resolved to its stored spelling, everything the planner checks checked. Made
/// by [`create_plan`](super::create_plan), for looking at: its `Display` form is its
/// text, the lines an `EXPLAIN` gives; it has a `Debug` form; and what it holds is not
/// part of the API.
///
/// The plan of `EXPLAIN <statement>` is the plan of the statement, marked
/// (`docs/sql-explain-plan.md`, section 9): the flag says so, and the executor gives its
/// text and runs nothing; that of `EXPLAIN ESTIMATE <statement>` is the same with every
/// block estimated, its text with the numbers (`docs/sql-estimate-plan.md`, section 8).
pub struct Plan(pub(super) Node, pub(super) Explain);

impl Plan {
    /// Has the statement's query give its large values by reference, where it can
    /// ([`block::refer`]).
    pub(super) fn refer(&mut self) {
        block::refer(&mut self.0);
    }
}

/// What an `ALTER TABLE` changes (`docs/sql-alter-table-plan.md`): the table's handle, read
/// when the plan was made, and the action.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct AlterTable {
    pub(super) table: Table,
    pub(super) action: Alter,
}

/// An action of `ALTER TABLE` the layer runs.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Alter {
    /// `ADD [COLUMN]`: the column, its name as written and its collation the stored one,
    /// and its fill value, what the rows written before it read (`Value::Null` for none):
    /// not a default.
    Add { column: Column, fill: Value },
    /// `DROP [COLUMN]` of the column of this stored name.
    Drop { column: String },
}

/// Whether a plan is an `EXPLAIN`'s, and which.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Explain {
    /// A statement's own plan, run when executed.
    No,
    /// `EXPLAIN`: its text.
    Plan,
    /// `EXPLAIN ESTIMATE`: its text, with an `estimate:` line under each read and block.
    Estimate,
}

/// A plan's step.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Node {
    /// `CREATE TABLE`: the definition `tables` is given, every name a stored one.
    CreateTable {
        name: String,
        columns: Vec<Column>,
        indexes: Vec<Index>,
    },
    /// `DROP TABLE` of the table of this stored name.
    DropTable { name: String },
    /// `CREATE INDEX`: the index, every name a stored one, built on the table.
    CreateIndex { table: Table, index: Index },
    /// `DROP INDEX` of the index of this stored name, from its table.
    DropIndex { table: Table, index: String },
    /// `ANALYZE` (`docs/sql-statistics-plan.md`, section 6): each table analysed in
    /// turn, the one named or every table of the partition in the order of their names.
    Analyze { tables: Vec<Table> },
    /// `ALTER TABLE ... ADD` or `DROP` (`docs/sql-alter-table-plan.md`): one call on
    /// `tables`. Boxed: a column and a value inline would widen every node, whose every
    /// variant sits in the frames of the derived traits under every level of subqueries.
    AlterTable(Box<AlterTable>),
    /// A query on one source: its rows read by `access`, those whose filter is TRUE
    /// kept, sorted by `order` and cut to `window`, and the outputs of each made a
    /// result row.
    Query {
        source: Source,
        access: Access,
        /// BOOLEAN, or an untyped NULL. For an index, what is left of the `WHERE`
        /// once the ranges answer their conjuncts.
        filter: Option<Bound>,
        output: Vec<Output>,
        /// The sort keys of the `ORDER BY`, those that fold to a constant left out.
        order: Vec<Key>,
        /// The `LIMIT` and its `OFFSET`.
        window: Option<Window>,
        /// The grouping of an aggregate query (`docs/sql-aggregates-plan.md`): `output`,
        /// `order` and its own `having` are then bound against the group row, the
        /// source's columns and then the aggregates, and its rows are read in row id
        /// order.
        group: Option<Box<Group>>,
        /// `SELECT DISTINCT`: the collation each result column is compared by. `order`
        /// is bound as without it, and evaluated for the row kept of equal result rows.
        distinct: Option<Vec<Option<String>>>,
        /// What it is expected to give and to cost, and the rows its read is expected to
        /// gather (`docs/sql-estimate-plan.md`, section 5), [`Note::NONE`] where its block
        /// is not estimated: a note, equal to any other, and last.
        estimate: Note,
    },
    /// A query on several sources (`docs/sql-joins-plan.md`): the joined rows its steps
    /// give, in the loops' order, then as a [`Node::Query`]'s: `output`, `order`, `group`
    /// and `distinct` bound against the joined row, the sources' columns side by side in
    /// the order written.
    Join {
        /// The sources in the order of the loops, the outermost first.
        steps: Vec<Step>,
        /// The groups the outer joins fill with NULLs.
        fills: Vec<Fill>,
        output: Vec<Output>,
        order: Vec<Key>,
        window: Option<Window>,
        group: Option<Box<Group>>,
        distinct: Option<Vec<Option<String>>>,
        /// Where the loops are read in their keys' order (`docs/sql-ordered-reads-plan.md`,
        /// section 14): how many keys they hold, their budget and their fallback. `None` is a
        /// join as before, its keys sorted. Boxed: one slot in the derived traits.
        keys_held: Option<Box<KeysHeld>>,
        /// As a [`Node::Query`]'s.
        estimate: Note,
    },
    /// `INSERT`: the rows, each a value for each column of `table` in order.
    Insert { table: Target, rows: Rows },
    /// `UPDATE`: the rows `access` reads and `filter` keeps, each given `set`, a value
    /// for each column of this stored name, bound against the row as read.
    Update {
        table: Target,
        access: Access,
        /// As a query's.
        filter: Option<Bound>,
        set: Vec<(String, Bound)>,
        /// As a query's: the rows of the window are the ones written.
        order: Vec<Key>,
        window: Option<Window>,
        /// As a query's, under `EXPLAIN ESTIMATE` alone.
        estimate: Note,
    },
    /// `DELETE`: the rows `access` reads and `filter` keeps.
    Delete {
        table: Target,
        access: Access,
        /// As a query's.
        filter: Option<Bound>,
        /// As a query's: the rows of the window are the ones deleted.
        order: Vec<Key>,
        window: Option<Window>,
        /// As a query's, under `EXPLAIN ESTIMATE` alone.
        estimate: Note,
    },
    /// A compound query (`docs/sql-union-plan.md`): the rows of its arms in turn, those of
    /// the first `once` given once, then sorted by `order` and cut to `window`.
    Union(Box<Union>),
    /// `IF NOT EXISTS` on something there, or `IF EXISTS` on something missing.
    Nothing,
}

impl Node {
    /// A query's result columns, of a [`Node::Query`], a [`Node::Join`] or a
    /// [`Node::Union`].
    pub(super) fn output(&self) -> &[Output] {
        match self {
            Node::Query { output, .. } | Node::Join { output, .. } => output,
            Node::Union(union) => &union.output,
            other => unreachable!("not a query: {other:?}"),
        }
    }
}

/// A compound query (`docs/sql-union-plan.md`, section 9): two `SELECT`s or more joined
/// by `UNION` or `UNION ALL`, and the tail after the last.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Union {
    /// Each `SELECT`'s plan in the order written, a [`Node::Query`] or a [`Node::Join`]
    /// with no sort key and no window; every one gives a row of `output`'s length, but
    /// under `EXISTS`, where the items of a chain of `UNION ALL` alone are left out.
    pub(super) arms: Vec<Node>,
    /// How many of the first arms' rows are given once: those up to the arm after the
    /// last plain `UNION`; 0 for a chain of `UNION ALL` alone.
    pub(super) once: usize,
    /// The collation each result column is compared by, as a `DISTINCT`'s; empty where
    /// `once` is 0.
    pub(super) by: Vec<Option<String>>,
    /// The result columns: the first arm's names, the types of section 4, each value the
    /// column of the result row.
    pub(super) output: Vec<Output>,
    /// The sort keys, bound against the result row.
    pub(super) order: Vec<Key>,
    pub(super) window: Option<Window>,
    /// As a [`Node::Query`]'s: a note, equal to any other, and last.
    pub(super) estimate: Estimate,
}

/// A query bound (`docs/sql-planner-form-plan.md`, section 5), as a subquery or a
/// statement's: its blocks, with no read chosen; for each result column where its
/// collation comes from, as a comparison of it takes it (`None` for no collation); and
/// for each its select item's span, `None` for a column of `*` or `t.*` (for a compound,
/// the item that gave the column its type: `docs/sql-union-plan.md`, section 5).
pub(in crate::sql) struct Planned {
    pub(in crate::sql) blocks: block::Blocks,
    pub(in crate::sql) origins: Vec<Option<Origin>>,
    pub(in crate::sql) spans: Vec<Option<Span>>,
}

/// What planning a statement reads wherever in it (`docs/sql-subqueries-plan.md`,
/// section 15): the transaction, the statement's text, the values of its parameters,
/// and the choices a test gives; and, for the binder, what binds a subquery of an
/// expression.
pub(super) struct Cx<'a, C: Connector> {
    pub(super) tx: &'a Tx<C>,
    pub(super) text: &'a str,
    pub(super) params: &'a Params,
    pub(super) choices: &'a Choices,
    /// Whether the statement's own blocks are estimated: under `EXPLAIN ESTIMATE`
    /// (`docs/sql-estimate-plan.md`, section 3). A subquery's always are.
    pub(super) estimate: bool,
    /// Whether the block is read inside a subquery in `FROM`, with the choices of the
    /// block it stands in (`block::read_derived`), whose lengths, a test's, are not its
    /// own ([`Cx::lengths`]).
    pub(super) in_from: bool,
}

impl<C: Connector> Cx<'_, C> {
    /// The lengths a test gives the block's sources: none inside a subquery in `FROM`,
    /// where the choices' are the sources' of the block around.
    pub(super) fn lengths(&self) -> Option<&[u64]> {
        match self.in_from {
            true => None,
            false => self.choices.lengths.as_deref(),
        }
    }

    /// Which statistics the block's sources are estimated with
    /// (`docs/sql-statistics-plan.md`, section 12): as the choices say, but none of those a
    /// test gives inside a subquery in `FROM`, whose sources are not the block's around.
    pub(super) fn analysed(&self) -> Analysed {
        match self.choices.analysed() {
            Analysed::Given(_) if self.in_from => Analysed::Ignored,
            other => other,
        }
    }
}

impl<C: Connector> Plans for Cx<'_, C> {
    /// The bind half alone (`docs/sql-planner-form-plan.md`, section 6): its reads are
    /// chosen when the read half of the block around it runs, with the choices a subquery
    /// takes.
    fn subquery(&self, query: &Query, around: &mut dyn Enclosing) -> Result<Planned, Error> {
        // The walk let it through; this reads nothing, and says whether it groups.
        let grouped = query::check(query)?;
        query::bound(self, query, grouped, Around::Query(around))
    }
}

impl<C: Connector> Clone for Cx<'_, C> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<C: Connector> Copy for Cx<'_, C> {}

/// A source of a join, at its place in the loops (`docs/sql-joins-plan.md`, sections 7
/// to 9): the table, where its columns start in the joined row (which is in the order
/// written), and how its rows are read.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Step {
    pub(super) source: Source,
    pub(super) start: usize,
    pub(super) read: Reading,
    /// What its read is expected to gather and give (`docs/sql-estimate-plan.md`, section
    /// 5): a note, equal to any other, and last.
    pub(super) estimate: Stepped,
}

/// How a step's rows are read. Every filter is over the joined row, the step's row
/// written at its start. Its `Debug` form leaves out a lookup's `ids` where they are sorted,
/// so that a plan's form is as it was before a lookup could be read in order.
#[derive(Clone, PartialEq)]
pub(super) enum Reading {
    /// Read by `access` (`Ids::Sorted` for an index), the rows `filter` keeps: for the
    /// first step its rows in turn, and for a later one held (or, past the budget, read
    /// again for each outer row), each tried against `joining` for each outer row.
    Held {
        access: Access,
        /// What the ranges leave of the conjuncts that read this source alone.
        filter: Option<Bound>,
        /// The conjuncts here that read an outer source too.
        joining: Option<Bound>,
        /// The key its held rows are searched by for each outer row, where equalities of
        /// `joining` join it (`docs/sql-new-reads-plan.md`, section 4): `None` for every held
        /// row tried. Boxed: one slot in the derived traits.
        keyed: Option<Box<Keyed>>,
    },
    /// Looked up: the index of this stored name read for each outer row at the ranges
    /// its `values` make from that row, each row read by id and tried against what the
    /// ranges leave, `filter` and then `joining`; its ids sorted, or, a link of a chain of
    /// loops read in their keys' order, in the index's order (`ids`,
    /// `docs/sql-ordered-reads-plan.md`, section 7).
    Lookup {
        index: String,
        values: Vec<Template>,
        filter: Option<Bound>,
        joining: Option<Bound>,
        ids: Ids,
        /// What the new-reads plan reads it by (`docs/sql-new-reads-plan.md`, sections 5 to
        /// 7, 14).
        looking: Looking,
    },
}

/// How a lookup is read beyond its ranges (`docs/sql-new-reads-plan.md`, sections 5 to 7):
/// each flag off as before the plan. Its `Debug` form leaves out `batch` where it is off, so
/// that a lookup's form is as it was before section 7.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Looking {
    /// Where its ranges come to a scan, its table held once, the rows its own filter keeps,
    /// and tried for that outer row and every later one that scans (section 5).
    pub(super) scan_held: bool,
    /// The rows it gave after its own filter kept by the bytes of its values, up to
    /// `KEPT_LOOKUPS` keys (section 6).
    pub(super) kept: bool,
    /// The rows of its last key kept (section 6).
    pub(super) last: bool,
    /// Its outer rows gathered a batch at a time, and every id of the batch read once, in
    /// row id order (section 7).
    pub(super) batch: bool,
}

impl fmt::Debug for Looking {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = f.debug_struct("Looking");
        s.field("scan_held", &self.scan_held)
            .field("kept", &self.kept)
            .field("last", &self.last);
        if self.batch {
            s.field("batch", &self.batch);
        }
        s.finish()
    }
}

impl fmt::Debug for Reading {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Reading::Held {
                access,
                filter,
                joining,
                keyed,
            } => {
                let mut s = f.debug_struct("Held");
                s.field("access", access)
                    .field("filter", filter)
                    .field("joining", joining);
                // Left out where there is none, so that a plan's form is as it was.
                if let Some(keyed) = keyed {
                    s.field("keyed", keyed);
                }
                s.finish()
            }
            Reading::Lookup {
                index,
                values,
                filter,
                joining,
                ids,
                looking,
            } => {
                let mut s = f.debug_struct("Lookup");
                s.field("index", index)
                    .field("values", values)
                    .field("filter", filter)
                    .field("joining", joining);
                if *ids != Ids::Sorted {
                    s.field("ids", ids);
                }
                // Left out where it is as before the new-reads plan.
                if *looking != Looking::default() {
                    s.field("looking", looking);
                }
                s.finish()
            }
        }
    }
}

/// A held table's key (`docs/sql-new-reads-plan.md`, section 4): one part for each equality
/// of the step's `joining` that joins a column of the held source to a value of the tables
/// before it, compared as an index orders them in one type. The held rows whose key has no
/// NULL are sorted by it, and then by their place, at the first probe; each outer row's
/// values find the run of equal keys, whose rows are tried in held order. The equalities stay
/// in `joining`: the key need only never lose a row.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Keyed {
    pub(super) parts: Vec<KeyPart>,
}

/// A part of a [`Keyed`]: the held source's column, its place among the source's columns;
/// the equality, its place among the step's `joining` conjuncts ([`joining_conjuncts`]);
/// whether the value is its left operand (the column then its right); and the collation the
/// equality compares by (`None` for a type that is not TEXT). The value is read from the
/// equality itself, so that no expression of the plan is held twice.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct KeyPart {
    pub(super) column: usize,
    pub(super) conjunct: usize,
    pub(super) value_left: bool,
    pub(super) collation: Option<String>,
}

/// The conjuncts of a step's `joining`, as the planner joined them (`join::and`): the
/// operands of its `AND`, or itself alone.
pub(super) fn joining_conjuncts(joining: &Bound) -> &[Bound] {
    match joining {
        Bound::Logical {
            op: sqlparse::ast::LogicalOp::And,
            operands,
        } => operands,
        other => std::slice::from_ref(other),
    }
}

impl KeyPart {
    /// The value this part's equality compares the column with, of `joining`'s conjuncts.
    pub(super) fn value<'a>(&self, joining: &'a Bound) -> &'a Bound {
        let Bound::Compare { left, right, .. } = &joining_conjuncts(joining)[self.conjunct] else {
            unreachable!("a key's part is an equality");
        };
        match self.value_left {
            true => left,
            false => right,
        }
    }
}

/// How a join's loops read in their keys' order stop and give up
/// (`docs/sql-ordered-reads-plan.md`, sections 4 and 6): the first `count` of the node's keys
/// they hold, which a run of rows is compared by (all of them where the loops hold every
/// key); past `budget` rows read at the first step, before its filter, the loops give up
/// and `fallback` is read and sorted in their place.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct KeysHeld {
    pub(super) count: usize,
    pub(super) budget: u64,
    pub(super) fallback: Fallback,
}

/// What loops in their keys' order read past their budget (`docs/sql-ordered-reads-plan.md`,
/// section 6).
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Fallback {
    /// The cheapest loops sorted, the plan the block would have had: for each of their
    /// steps, the place among the loops' steps of its source, and its read; and their groups'
    /// fills. It holds no source, and is made only where no conjunct holds a subquery.
    Loops { steps: Vec<Fell>, fills: Vec<Fill> },
    /// The same loops, sorted: the first step's read again with its ids sorted (a scan for
    /// an index read whole), and every other step as it is.
    Same,
}

/// A step of a fallback's loops (`docs/sql-ordered-reads-plan.md`, section 6): the place
/// among the loops' steps of its source, whose start it takes, and its read.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Fell {
    pub(super) source: usize,
    pub(super) read: Reading,
}

/// A group an outer join fills with NULLs (`docs/sql-joins-plan.md`, section 11): the
/// steps `first..=last`.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Fill {
    pub(super) first: usize,
    pub(super) last: usize,
    /// The conjuncts inside it that read none of its tables: for the outer row, before
    /// its first table is tried.
    pub(super) before: Option<Bound>,
    /// The conjuncts that wait for it: for the joined row, its rows or its NULLs.
    pub(super) after: Option<Bound>,
}

/// What a test gives the planner in place of its choices for a join
/// (`docs/sql-joins-plan.md`, section 10). Nothing outside the crate can give it one.
#[derive(Debug, Clone, Default, PartialEq)]
pub(in crate::sql) struct Choices {
    pub(in crate::sql) order: LoopOrder,
    pub(in crate::sql) reads: Reads,
    /// Each source's length, in the order written, in place of the lengths read.
    pub(in crate::sql) lengths: Option<Vec<u64>>,
    /// Whether a block's conditions are rewritten before its reads are chosen
    /// (`docs/sql-conditions-plan.md`, section 14): on, but in the reference.
    pub(in crate::sql) rewrites: Rewrites,
    /// Which tables' ranges are counted (`docs/sql-counts-plan.md`, section 4): `None` for
    /// [`Counts::Chosen`], or [`Counts::Never`] under an order, reads or lengths given.
    pub(in crate::sql) counts: Option<Counts>,
    /// How a table's read over its own conjuncts is picked (`docs/sql-counts-plan.md`,
    /// section 6): `None` for [`Pick::Chosen`], or [`Pick::Rule`] under an order, reads or
    /// lengths given.
    pub(in crate::sql) pick: Option<Pick>,
    /// Which statistics a plan reads (`docs/sql-statistics-plan.md`, section 12): `None`
    /// for [`Analysed::Read`], or [`Analysed::Ignored`] in the reference and under an
    /// order, reads or lengths given.
    pub(in crate::sql) statistics: Option<Analysed>,
    /// Which correlated subqueries are made joins (`docs/sql-subquery-joins-plan.md`,
    /// section 3): `None` for the default, or [`Weigh::Never`] under an order, reads or
    /// lengths given.
    pub(in crate::sql) weigh: Option<Weigh>,
    /// Which of the heuristics plan's sections price and choose
    /// (`docs/sql-heuristics-plan.md`, section 13): `None` for [`Tuning::ALL`], or
    /// [`Tuning::NONE`] in the reference and under an order, reads or lengths given.
    pub(in crate::sql) tuning: Option<Tuning>,
    /// Which of the ordered-reads plan's sections read in an index's order
    /// (`docs/sql-ordered-reads-plan.md`, section 14): `None` for [`InOrder::ALL`], or
    /// [`InOrder::NONE`] in the reference and under an order, reads or lengths given.
    pub(in crate::sql) in_order: Option<InOrder>,
    /// Which of the new-reads plan's reads and heuristics are on
    /// (`docs/sql-new-reads-plan.md`, section 17): `None` for [`NewReads::ALL`], or
    /// [`NewReads::NONE`] in the reference and under an order, reads or lengths given.
    pub(in crate::sql) new_reads: Option<NewReads>,
    /// The order a filter's conjuncts are evaluated in (`docs/sql-filter-order-plan.md`,
    /// section 8): `None` for [`FilterOrder::CannotFailFirst`], in the reference and under
    /// an order, reads or lengths given too.
    pub(in crate::sql) filter_order: Option<FilterOrder>,
}

impl Choices {
    /// The choices a subquery is planned by (`docs/sql-subqueries-plan.md`, assumption
    /// 23): the reads, the rewrites, and the order chosen or as written, as the
    /// statement's query takes them; an order given, and the lengths given, are the
    /// statement's query's alone; what is counted and how a read is picked as the
    /// statement's query has them, settled before its order and lengths are dropped, so that
    /// under an order or lengths a test gives nothing is counted inside either, unless it
    /// says so (`docs/sql-counts-plan.md`, section 4, rule 5).
    pub(in crate::sql) fn for_subqueries(&self) -> Choices {
        Choices {
            order: match self.order {
                LoopOrder::Given(_) => LoopOrder::Chosen,
                ref order => order.clone(),
            },
            reads: self.reads,
            lengths: None,
            rewrites: self.rewrites,
            counts: Some(self.counted()),
            pick: Some(self.picking()),
            // Statistics a test gives are the statement's query's sources' alone.
            statistics: Some(match self.analysed() {
                Analysed::Given(_) => Analysed::Ignored,
                other => other,
            }),
            weigh: Some(self.weighed()),
            tuning: Some(self.tuned()),
            in_order: Some(self.in_order()),
            new_reads: Some(self.new_reads()),
            filter_order: Some(self.filter_order()),
        }
    }

    /// The order a filter's conjuncts are evaluated in (`docs/sql-filter-order-plan.md`,
    /// section 8): what a test gave, else those that cannot fail first. The one place this
    /// is decided.
    pub(in crate::sql) fn filter_order(&self) -> FilterOrder {
        self.filter_order.unwrap_or(FilterOrder::CannotFailFirst)
    }

    /// Whether a test gives an order, the reads or the lengths, under which nothing is
    /// counted and the rule picks, unless the test says otherwise
    /// (`docs/sql-counts-plan.md`, section 12).
    fn given(&self) -> bool {
        self.order != LoopOrder::Chosen || self.reads != Reads::Chosen || self.lengths.is_some()
    }

    /// Which tables' ranges are counted (`docs/sql-counts-plan.md`, section 4, rule 5): none
    /// in the reference; none under an order, reads or lengths a test gives, unless it
    /// gives the counts too; else as the choices say. The one place this is decided.
    pub(in crate::sql) fn counted(&self) -> Counts {
        match self.counts {
            _ if self.scanned() => Counts::Never,
            None if self.given() => Counts::Never,
            None => Counts::Chosen,
            Some(counts) => counts,
        }
    }

    /// How a table's read over its own conjuncts is picked (`docs/sql-counts-plan.md`,
    /// section 12): by the rule under an order, reads or lengths a test gives, unless it
    /// gives the pick too; else as the choices say. The one place this is decided.
    pub(in crate::sql) fn picking(&self) -> Pick {
        match self.pick {
            None if self.given() => Pick::Rule,
            None => Pick::Chosen,
            Some(pick) => pick,
        }
    }

    /// Which statistics a plan reads (`docs/sql-statistics-plan.md`, section 12): none in
    /// the reference; none under an order, reads or lengths a test gives, unless it gives
    /// them; else each table's, read when the plan is made. The one place this is decided.
    pub(in crate::sql) fn analysed(&self) -> Analysed {
        match &self.statistics {
            _ if self.scanned() => Analysed::Ignored,
            None if self.given() => Analysed::Ignored,
            None => Analysed::Read,
            Some(analysed) => analysed.clone(),
        }
    }

    /// Which correlated subqueries are made joins (`docs/sql-subquery-joins-plan.md`,
    /// section 3): none where [`Self::subjoins`] is false; none under an order, reads or
    /// lengths a test gives, unless it says which (the set is a source no such choice
    /// names: assumption 18); else [`WEIGHED`]. The one place this is decided.
    pub(in crate::sql) fn weighed(&self) -> Weigh {
        match self.weigh {
            _ if !self.subjoins() => Weigh::Never,
            None if self.given() => Weigh::Never,
            None => WEIGHED,
            Some(weigh) => weigh,
        }
    }

    /// Which of the heuristics plan's sections are on (`docs/sql-heuristics-plan.md`,
    /// section 13): none in the reference; none under an order, reads or lengths a test
    /// gives, unless it gives them; else every one. The one place this is decided.
    pub(in crate::sql) fn tuned(&self) -> Tuning {
        let tuning = match self.tuning {
            _ if self.scanned() => Tuning::NONE,
            None if self.given() => Tuning::NONE,
            None => Tuning::ALL,
            Some(tuning) => tuning,
        };
        // A slot priced only where the new-reads plan's term is on too
        // (`docs/sql-new-reads-plan.md`, section 2).
        Tuning {
            slots: tuning.slots && self.new_reads().slots,
            ..tuning
        }
    }

    /// Which of the new-reads plan's reads and heuristics are on
    /// (`docs/sql-new-reads-plan.md`, section 17): none in the reference; none under an
    /// order, reads or lengths a test gives, unless it gives them; else every one. The one
    /// place this is decided.
    pub(in crate::sql) fn new_reads(&self) -> NewReads {
        match self.new_reads {
            _ if self.scanned() => NewReads::NONE,
            None if self.given() => NewReads::NONE,
            None => NewReads::ALL,
            Some(new_reads) => new_reads,
        }
    }

    /// Which of the ordered-reads plan's sections are on (`docs/sql-ordered-reads-plan.md`,
    /// section 14): none in the reference; none under an order, reads or lengths a test
    /// gives, unless it gives them; else every one. The one place this is decided.
    pub(in crate::sql) fn in_order(&self) -> InOrder {
        match self.in_order {
            _ if self.scanned() => InOrder::NONE,
            None if self.given() => InOrder::NONE,
            None => InOrder::ALL,
            Some(in_order) => in_order,
        }
    }

    /// Whether every table is scanned, and every later one of a join held: the
    /// reference of a statement (`docs/sql-subqueries-plan.md`, section 13).
    pub(in crate::sql) fn scanned(&self) -> bool {
        self.reads == Reads::Held
    }

    /// Whether a block's conditions are rewritten (`docs/sql-conditions-plan.md`, section
    /// 14): where the rewrites are on, with the proofs or without, and the statement is not
    /// the reference, which is planned as written.
    pub(in crate::sql) fn rewrites(&self) -> bool {
        matches!(
            self.rewrites,
            Rewrites::On | Rewrites::Merges | Rewrites::Proofs | Rewrites::Conditions
        ) && !self.scanned()
    }

    /// Whether the pass's rules prove work away (`docs/sql-proofs-plan.md`, section 3):
    /// where the rewrites are on, with the merges or without, and the statement is not the
    /// reference.
    pub(in crate::sql) fn proofs(&self) -> bool {
        matches!(
            self.rewrites,
            Rewrites::On | Rewrites::Merges | Rewrites::Proofs
        ) && !self.scanned()
    }

    /// Whether a subquery in `FROM` is merged into the block around it, or has conditions
    /// carried into it (`docs/sql-from-merge-plan.md`, section 3): where the rewrites are on,
    /// with the subqueries made joins or without, and the statement is not the reference.
    pub(in crate::sql) fn merges(&self) -> bool {
        matches!(self.rewrites, Rewrites::On | Rewrites::Merges) && !self.scanned()
    }

    /// Whether a correlated subquery may be made a join (`docs/sql-subquery-joins-plan.md`,
    /// section 3): where the rewrites are on whole and the statement is not the reference.
    pub(in crate::sql) fn subjoins(&self) -> bool {
        self.rewrites == Rewrites::On && !self.scanned()
    }

    /// Whether a block planned by these choices may be estimated
    /// (`docs/sql-estimate-plan.md`, section 3): never in the reference, and never under an
    /// order and reads a test gives with no lengths, which reads no length.
    pub(in crate::sql) fn estimates(&self) -> bool {
        let given = self.order != LoopOrder::Chosen && self.reads != Reads::Chosen;
        !self.scanned() && !(given && self.lengths.is_none())
    }
}

/// The order a filter's conjuncts are evaluated in (`docs/sql-filter-order-plan.md`,
/// section 8): of each list, a `WHERE`'s, an `ON`'s, a `HAVING`'s, as `EXPLAIN` writes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(in crate::sql) enum FilterOrder {
    /// The order written: the plan as it was before the plan, its estimate too.
    Written,
    /// Those that cannot fail (`Bound::fails`) first, in the order written, then those that
    /// can, in the order written (section 2): the default.
    CannotFailFirst,
}

/// The rewrites of a block (`docs/sql-conditions-plan.md`, section 14;
/// `docs/sql-proofs-plan.md`, section 3; `docs/sql-from-merge-plan.md`, section 3).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(in crate::sql) enum Rewrites {
    /// Its conditions rewritten, its work proved away, its subqueries in `FROM` merged or
    /// carried into, and its correlated subqueries made joins where [`Choices::weighed`]
    /// says, but in the reference.
    #[default]
    On,
    /// Its conditions rewritten, its work proved away and its subqueries in `FROM` merged
    /// or carried into alone: a plan as it was before the subqueries made joins
    /// (`docs/sql-subquery-joins-plan.md`, section 3).
    Merges,
    /// Its conditions rewritten and its work proved away alone: a plan as it was before
    /// the merges.
    Proofs,
    /// Its conditions rewritten alone: a plan as it was before the proofs.
    Conditions,
    /// Planned as written, the reads chosen: a plan as it was before the rewrites.
    Off,
}

/// Which correlated subqueries are made joins (`docs/sql-subquery-joins-plan.md`, section
/// 3): a candidate of section 4 is kept as this says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(in crate::sql) enum Weigh {
    /// Where section 9's rule says, as step 5's gate decided it: the default.
    Rule,
    /// Where the estimate says the block costs less (section 10): a set alone.
    Chosen,
    /// Every candidate: for the tests.
    Always,
    /// None.
    Never,
}

/// The sections of the heuristics plan that are on (`docs/sql-heuristics-plan.md`,
/// section 13), each a rule the planner prices or chooses by, which a test can take out
/// alone. The executor's walk bounded by its ids (section 3) has no switch: a test forces
/// it by the factor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::sql) struct Tuning {
    /// A row by id priced by the table's length, a lookup's rows the same (section 4; gate
    /// 2 reversed gate 1's decision 8, a lookup's rows at random).
    pub(in crate::sql) lengths: bool,
    /// A search priced by what it reads, and by the table's length (section 5, and gate 1's
    /// decision 3).
    pub(in crate::sql) searches: bool,
    /// The ordered read taken only with a margin, its budget and its fallback, and a
    /// holding candidate picked sorted read sorted (section 6).
    pub(in crate::sql) ordered: bool,
    /// A held table's rows priced as held, and a table read again paying a try for each of
    /// its rows (section 7's first fix).
    pub(in crate::sql) holds: bool,
    /// Stage 6's rule widened by statistics: an aggregate, an `IN` and a `NOT IN` where an
    /// index answers the correlation, and an `EXISTS` and a `NOT EXISTS` whose outer
    /// columns have many values (section 8).
    pub(in crate::sql) subjoins: bool,
    /// A subquery in `FROM` merged into a block run for each row where an index then
    /// answers an equality to a captured value (section 9).
    pub(in crate::sql) runs: bool,
    /// An index's slots read priced, `SLOT` each, in every read of an index
    /// (`docs/sql-new-reads-plan.md`, section 2): on only where [`NewReads::slots`] is too,
    /// as [`Choices::tuned`] decides.
    pub(in crate::sql) slots: bool,
}

impl Tuning {
    /// Every section on: the default.
    pub(in crate::sql) const ALL: Tuning = Tuning {
        lengths: true,
        searches: true,
        ordered: true,
        holds: true,
        subjoins: true,
        runs: true,
        slots: true,
    };

    /// Every section off: the prices and choices as they were before the plan.
    pub(in crate::sql) const NONE: Tuning = Tuning {
        lengths: false,
        searches: false,
        ordered: false,
        holds: false,
        subjoins: false,
        runs: false,
        slots: false,
    };
}

/// The reads and heuristics of the new-reads plan that are on
/// (`docs/sql-new-reads-plan.md`, section 17): a field a read, which a test can take out
/// alone, one a heuristic (section 19), each a rule that judges a case the estimate cannot
/// price, whose field off leaves its section as it is without the heuristic; the slot's
/// price; and the margin. Under `NONE` every plan is the plan before the plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::sql) struct NewReads {
    /// A held table keyed by the columns an equality joins it on (section 4).
    pub(in crate::sql) keyed: bool,
    /// A value known from the outer row as a lookup's and a key's: an expression, a
    /// correlated scalar subquery, a `LIKE`'s stem (section 5).
    pub(in crate::sql) values: bool,
    /// Lookups kept by their values (section 6).
    pub(in crate::sql) kept: bool,
    /// Lookups a batch of outer rows at a time (section 7).
    pub(in crate::sql) batched: bool,
    /// `count` from an index's length or its ranges' counts (section 9).
    pub(in crate::sql) counted: bool,
    /// `min` and `max` from a range's two ends, and an uncorrelated quantified comparison's
    /// edges (section 9).
    pub(in crate::sql) ends: bool,
    /// A grouping by hops along an index (section 10).
    pub(in crate::sql) hops: bool,
    /// Several indexes read for one table (section 11).
    pub(in crate::sql) merged: bool,
    /// An index read past a first column (section 12).
    pub(in crate::sql) skipped: bool,
    /// Only the columns a block names read and held (section 13).
    pub(in crate::sql) named: bool,
    /// An index read alone (section 14).
    pub(in crate::sql) alone: bool,
    /// A lookup gives way to a keyed hold by the estimate (section 4).
    pub(in crate::sql) keyed_over_lookup: bool,
    /// A lookup that scans holds its table (section 5).
    pub(in crate::sql) hold_scan: bool,
    /// Lookups kept where the outer rows repeat their values (`KEPT_FROM`, section 6).
    pub(in crate::sql) kept_from: bool,
    /// Lookups batched past `BATCH_LENGTH` rows (section 7).
    pub(in crate::sql) batch_length: bool,
    /// A grouping by hops and a skip tried on a table not analysed (`TRIAL_SHARE`, sections
    /// 10 and 12).
    pub(in crate::sql) on_trial: bool,
    /// An `OR`'s merged read weighed by cost (section 11).
    pub(in crate::sql) or_by_cost: bool,
    /// An `AND`'s merged read within `MET_SHARE` (section 11).
    pub(in crate::sql) met_share: bool,
    /// A held row's bytes by the share of its columns named (`NAMED_BYTES`, section 13).
    pub(in crate::sql) named_bytes: bool,
    /// An index's slots priced in every read of an index (`SLOT`, section 2).
    pub(in crate::sql) slots: bool,
    /// Stage 6's rule weighed where an index answers the correlation, the set priced keyed
    /// (`sub::rule_takes`, gate 1's decision): with `keyed`.
    pub(in crate::sql) rule_keyed: bool,
    /// The margin: off, a new read is taken wherever it applies, the first way, nothing
    /// weighed, for the tests.
    pub(in crate::sql) margin: bool,
}

impl NewReads {
    /// Every read and heuristic on, and the margin: the default.
    pub(in crate::sql) const ALL: NewReads = NewReads {
        keyed: true,
        values: true,
        kept: true,
        batched: true,
        counted: true,
        ends: true,
        hops: true,
        merged: true,
        skipped: true,
        named: true,
        alone: true,
        keyed_over_lookup: true,
        hold_scan: true,
        kept_from: true,
        batch_length: true,
        on_trial: true,
        or_by_cost: true,
        met_share: true,
        named_bytes: true,
        slots: true,
        rule_keyed: true,
        margin: true,
    };

    /// Every read off: the plans as they were before the plan.
    pub(in crate::sql) const NONE: NewReads = NewReads {
        keyed: false,
        values: false,
        kept: false,
        batched: false,
        counted: false,
        ends: false,
        hops: false,
        merged: false,
        skipped: false,
        named: false,
        alone: false,
        keyed_over_lookup: false,
        hold_scan: false,
        kept_from: false,
        batch_length: false,
        on_trial: false,
        or_by_cost: false,
        met_share: false,
        named_bytes: false,
        slots: false,
        rule_keyed: false,
        margin: false,
    };
}

/// The sections of the ordered-reads plan that are on (`docs/sql-ordered-reads-plan.md`,
/// section 14), each a read in an index's order a test can take out alone, and the five
/// heuristics, each a rule that judges a case the estimate cannot price; a heuristic's field
/// off leaves its section as it is without the heuristic (section 18). The scope's classes
/// and fixed columns `order::held` reads (section 3, rules 2 and 5) go with `joins`, whose
/// case they were written for: a choice the plan left open (its step 1 notes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::sql) struct InOrder {
    /// A join read in its keys' order (sections 4 to 6), and `held`'s classes.
    pub(in crate::sql) joins: bool,
    /// Keys past the first table, a lookup read in its index's order (section 7).
    pub(in crate::sql) chains: bool,
    /// An index that holds the first keys, each run sorted (section 8).
    pub(in crate::sql) runs: bool,
    /// A made read in its index's order (section 9).
    pub(in crate::sql) made: bool,
    /// A read of one table that gives up carries on (section 10).
    pub(in crate::sql) carried: bool,
    /// The tail carried into a compound's arms (section 11).
    pub(in crate::sql) arms: bool,
    /// A grouping read in its keys' order, and the groups read backwards (section 12).
    pub(in crate::sql) groups: bool,
    /// Stage 6's rule 14 lifted (section 13).
    pub(in crate::sql) sorted_blocks: bool,
    /// The same loops, sorted, as a join's second fallback (`SAME_LOOPS_TIMES`, section 6).
    pub(in crate::sql) same_loops: bool,
    /// A run's or a group's length guessed taken by the wider margin (`ON_A_GUESS`,
    /// sections 8 and 12).
    pub(in crate::sql) guesses: bool,
    /// A made read weighed by statistics (section 9).
    pub(in crate::sql) made_weighed: bool,
    /// A lookup in its index's order priced by the table's length (`OUT_OF_ORDER`,
    /// section 7).
    pub(in crate::sql) out_of_order: bool,
    /// Rule 14 by the runs a block may make (section 13).
    pub(in crate::sql) runs_expected: bool,
    /// A select item's subquery of rule 14's block made a join where the block sorts whatever
    /// is done, as within the budget, and priced either way (`docs/sql-rule14-items-plan.md`,
    /// sections 3 and 4; criterion 4 of its gate 1); off, every such plan is gate 2's. It
    /// stands only where the set is keyed (`NewReads::keyed`): unkeyed, gate 2's too.
    pub(in crate::sql) items_sorted: bool,
    /// The margin: off, a read in order is taken wherever the keys allow, the first way,
    /// nothing weighed, for the tests.
    pub(in crate::sql) margin: bool,
}

impl InOrder {
    /// Every section and heuristic on, and the margin: the default.
    pub(in crate::sql) const ALL: InOrder = InOrder {
        joins: true,
        chains: true,
        runs: true,
        made: true,
        carried: true,
        arms: true,
        groups: true,
        sorted_blocks: true,
        same_loops: true,
        guesses: true,
        made_weighed: true,
        out_of_order: true,
        runs_expected: true,
        items_sorted: true,
        margin: true,
    };

    /// Every section off: the plans as they were before the plan.
    pub(in crate::sql) const NONE: InOrder = InOrder {
        joins: false,
        chains: false,
        runs: false,
        made: false,
        carried: false,
        arms: false,
        groups: false,
        sorted_blocks: false,
        same_loops: false,
        guesses: false,
        made_weighed: false,
        out_of_order: false,
        runs_expected: false,
        items_sorted: false,
        margin: false,
    };
}

/// What [`Choices::weighed`] gives where nothing says otherwise
/// (`docs/sql-subquery-joins-plan.md`, section 3): the rule, for all five forms, as its step
/// 5's gate decided it (29 November 2026).
pub(in crate::sql) const WEIGHED: Weigh = Weigh::Rule;

/// Which tables' ranges of constants are counted (`docs/sql-counts-plan.md`, section 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(in crate::sql) enum Counts {
    /// A table of at least `COUNTED_ROWS` rows, by the rules of section 4.
    Chosen,
    /// None.
    Never,
    /// Every table, whatever its length, the rest of section 4's rules kept: for the
    /// tests, whose tables are short.
    Always,
}

/// Which statistics a plan reads (`docs/sql-statistics-plan.md`, section 12).
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(in crate::sql) enum Analysed {
    /// Each table's, as the last analysis left them.
    Read,
    /// None: every table is estimated as not analysed.
    Ignored,
    /// These, one for each source of the statement's query in the order written, in place
    /// of those read: for the tests. Its subqueries read none.
    Given(Vec<Option<Statistics>>),
}

/// How a table's read over its own conjuncts is picked among its candidates
/// (`docs/sql-counts-plan.md`, section 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(in crate::sql) enum Pick {
    /// By cost where the table is counted, else the first, the rule's.
    Chosen,
    /// The first candidate, the rule's, counted or not.
    Rule,
    /// The `k`th candidate of every table, from 0, the last where there are fewer: so
    /// that every candidate's plan can be run.
    Nth(usize),
}

/// The order of the loops.
#[derive(Debug, Clone, Default, PartialEq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(in crate::sql) enum LoopOrder {
    /// The planner's, by its estimate.
    #[default]
    Chosen,
    /// Each run's tables in the order written.
    Written,
    /// This order, of the sources' places in the order written: one the runs allow.
    Given(Vec<usize>),
}

/// The reads of a join's tables.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(in crate::sql) enum Reads {
    /// The planner's, by its estimate.
    #[default]
    Chosen,
    /// Every table scanned, and every later one held: the reference of the order.
    Held,
    /// A later table looked up wherever an index answers a conjunct with an outer
    /// column, held otherwise.
    Lookups,
}

/// Where the rows of an `INSERT` come from.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Rows {
    /// `VALUES`: each row a value for each column of the table in order, `Const(Null)`
    /// for a column the list leaves out, bound against no columns.
    Values(Vec<Vec<Bound>>),
    /// A query: its plan, a [`Node::Query`], a [`Node::Join`] or a [`Node::Union`], and
    /// for each column of the table the result column it takes, `None` for a column the
    /// list leaves out.
    Query {
        query: Box<Node>,
        places: Vec<Option<usize>>,
    },
}

/// The table a query reads. A table's alias, as the statement wrote it (`None` for
/// none), is kept for the text of an `EXPLAIN` (`docs/sql-explain-plan.md`, section 9):
/// no `Debug` form shows it.
#[derive(Clone, PartialEq)]
pub(super) enum Source {
    /// A table of the partition, how the block names it and what it reads of it.
    Table(Table, As),
    System(SystemTable, Option<Box<str>>),
    /// A subquery in `FROM` (`docs/sql-subqueries-plan.md`, section 10).
    Derived(Box<Derived>),
}

/// How a block names a table of the partition, and what it reads of it: the alias as written,
/// for the text alone, and the places of the columns the block names of the table, every
/// filter that runs on its rows among them, read alone where given
/// (`docs/sql-new-reads-plan.md`, section 13). One pointer wide, so that a source is no wider
/// for it; no `Debug` form shows it.
#[derive(Clone, Default, PartialEq)]
pub(super) struct As(Option<Box<AsOf>>);

/// What an [`As`] holds.
#[derive(Clone, Default, PartialEq)]
struct AsOf {
    alias: Option<Box<str>>,
    columns: Option<Box<[usize]>>,
    alone: Option<Alone>,
    /// The places of the columns whose large values are given by reference.
    referred: Option<Box<[usize]>>,
}

/// A table's read of an index alone (`docs/sql-new-reads-plan.md`, section 14): every column
/// its block names taken from the index, no row read. Held on the source's [`As`], so that
/// every read of the source through this index takes it, and any other (a fallback's through
/// another index, a scan) reads the rows.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Alone {
    /// The index read so.
    pub(super) index: String,
    /// Each row's first column of the index from its entry, where no range fixes it: a slot
    /// whose prefix does not give the value (all zeros on INTEGER or REAL) reads its row.
    pub(super) first: bool,
    /// How many of the index's first columns each range holds to one value, the value each
    /// row's: a range that does not (a made read's) reads its rows.
    pub(super) fixed: usize,
    /// The places in the table of the index's first `max(fixed, 1)` columns.
    pub(super) places: Vec<usize>,
}

impl As {
    /// A table named by `alias`, or by its own name.
    pub(super) fn alias_of(alias: Option<Box<str>>) -> As {
        As(alias.map(|alias| {
            Box::new(AsOf {
                alias: Some(alias),
                ..AsOf::default()
            })
        }))
    }

    /// The alias as written.
    pub(super) fn alias(&self) -> Option<&str> {
        self.0.as_ref()?.alias.as_deref()
    }

    /// The table to go by `name`.
    pub(super) fn set_alias(&mut self, name: &str) {
        self.0.get_or_insert_default().alias = Some(name.into());
    }

    /// The places of the columns read, where not every one.
    pub(super) fn columns(&self) -> Option<&[usize]> {
        self.0.as_ref()?.columns.as_deref()
    }

    /// Reads the columns at `columns` alone, or with `None` every one.
    pub(super) fn set_columns(&mut self, columns: Option<Vec<usize>>) {
        match (&mut self.0, columns) {
            (None, None) => {}
            (of, columns) => {
                of.get_or_insert_default().columns = columns.map(Vec::into_boxed_slice)
            }
        }
    }

    /// The places of the columns whose large values are given by reference: each among
    /// [`columns`](Self::columns), which are then given.
    pub(super) fn referred(&self) -> &[usize] {
        let of = self.0.as_ref();
        of.and_then(|of| of.referred.as_deref()).unwrap_or_default()
    }

    /// Gives the large values of the columns at `referred`, of a table of `width`, by reference.
    pub(super) fn set_referred(&mut self, referred: Vec<usize>, width: usize) {
        if !referred.is_empty() {
            let of = self.0.get_or_insert_default();
            of.columns.get_or_insert_with(|| (0..width).collect());
            of.referred = Some(referred.into_boxed_slice());
        }
    }

    /// The read of an index alone, where the block reads one so.
    pub(super) fn alone(&self) -> Option<&Alone> {
        self.0.as_ref()?.alone.as_ref()
    }

    /// Reads the index of `alone` alone, or with `None` reads its rows.
    pub(super) fn set_alone(&mut self, alone: Option<Alone>) {
        match (&mut self.0, alone) {
            (None, None) => {}
            (of, alone) => of.get_or_insert_default().alone = alone,
        }
    }
}

/// A subquery in `FROM`: the name it goes by, its alias; its columns, its query's result
/// columns, each of its result column's type and, for TEXT, its item's collation, or
/// none; its number among the statement's subqueries, by which its rows are kept; and its
/// plan, a [`Node::Query`], a [`Node::Join`] or a [`Node::Union`], `Node::Nothing` while it
/// is bound, its blocks held until the read half of the block it stands in reads them
/// (`docs/sql-planner-form-plan.md`, section 6). Its `Debug` form is its name, its columns,
/// its number and its plan, without `once`.
#[derive(Clone, PartialEq)]
pub(super) struct Derived {
    pub(super) name: String,
    pub(super) columns: Vec<Column>,
    pub(super) id: usize,
    pub(super) node: Node,
    /// Whether the block that reads it runs once a statement, so that its rows may be handed
    /// on as they are made where that block reads it first (`docs/sql-from-rows-plan.md`,
    /// section 3): set as that block's own reads are chosen (`block::read_own`), and not where
    /// this is planned, since `sub::copy_of` moves one already planned out of a block run
    /// often into a set's, which runs once.
    pub(super) once: bool,
    /// Its blocks, `None` once `node` is its plan.
    pub(super) bound: Option<block::Blocks>,
}

impl fmt::Debug for Derived {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Derived")
            .field("name", &self.name)
            .field("columns", &self.columns)
            .field("id", &self.id)
            .field("node", &self.node)
            .finish()
    }
}

impl Source {
    /// Its stored name: `tables` for `system.tables`; a subquery's alias.
    pub(super) fn name(&self) -> &str {
        match self {
            Source::Table(table, _) => table.name(),
            Source::System(table, _) => table.name(),
            Source::Derived(derived) => &derived.name,
        }
    }

    /// How many columns it has.
    pub(super) fn width(&self) -> usize {
        match self {
            Source::Table(table, _) => table.columns().len(),
            Source::System(table, _) => table.columns().len(),
            Source::Derived(derived) => derived.columns.len(),
        }
    }

    /// Its columns, in the order of its rows' values.
    pub(super) fn columns(&self) -> Vec<Column> {
        match self {
            Source::Table(table, _) => table.columns().to_vec(),
            Source::System(table, _) => table.columns(),
            Source::Derived(derived) => derived.columns.clone(),
        }
    }
}

impl fmt::Debug for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Source::Table(table, _) => f.debug_tuple("Table").field(&table.name()).finish(),
            Source::System(table, _) => f.debug_tuple("System").field(&table.name()).finish(),
            Source::Derived(derived) => f
                .debug_struct("Derived")
                .field("name", &derived.name)
                .field("id", &derived.id)
                .field("node", &derived.node)
                .finish(),
        }
    }
}

/// The table a write changes, a table of the partition, and the columns an `UPDATE` or a
/// `DELETE` reads of it (`docs/sql-new-reads-plan.md`, section 13): a `Debug` form of its
/// name alone, as a query's source has.
#[derive(Clone, PartialEq)]
pub(super) struct Target(pub(super) Table, pub(super) As);

impl fmt::Debug for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Table").field(&self.0.name()).finish()
    }
}

/// How a query's rows are read (`docs/index-picking-plan.md`, section 7). Its `Debug` form
/// is written by hand, an index's `then` left out where there is none, so that a plan's
/// form is as it was before the heuristics plan.
#[derive(Clone, PartialEq)]
pub(super) enum Access {
    /// Every row, in row id order.
    Scan,
    /// The rows of these ranges of the index of this stored name, read as `ids` says.
    /// No ranges is a query that reads nothing (`a IN ()`). Read in the index's order, an
    /// ordered read the weighing took (`docs/sql-heuristics-plan.md`, section 6) holds its
    /// budget and its fallback in `then`; every other read holds none. Read in the index's
    /// order, one of one table that gives up carries on where `carry`
    /// (`docs/sql-ordered-reads-plan.md`, section 10): its fallback passes over the rows it
    /// read, its rows kept first.
    Index {
        index: String,
        ranges: Vec<Range>,
        ids: Ids,
        then: Option<Box<Then>>,
        carry: bool,
    },
    /// The rows of the ranges of the index of this stored name that `values` make when
    /// the read opens (`docs/sql-subqueries-plan.md`, section 8), read as `ids` says: in
    /// the index's order where it holds a tail's keys (`docs/sql-ordered-reads-plan.md`,
    /// section 9), giving up after `budget` rows by id where the weighing gave one, else
    /// after the executor's, onto the same ranges sorted, carrying on where `carry`
    /// (section 10).
    Made {
        index: String,
        values: Vec<Template>,
        ids: Ids,
        budget: Option<u64>,
        carry: bool,
    },
    /// The rows of several indexes' ranges (`docs/sql-new-reads-plan.md`, section 11): each
    /// part's ids gathered, then met or joined, an id that comes twice dropped, and read in
    /// row id order, by id or by a walk as [`Ids::Sorted`] reads them. Boxed whole.
    Merged(Box<Merged>),
    /// The rows of an index read past its first column (`docs/sql-new-reads-plan.md`, section
    /// 12), its ids sorted and read as [`Ids::Sorted`] reads them; past its budget, a scan.
    /// Boxed whole.
    Skipped(Box<Skipped>),
}

/// An index read past its first column (`docs/sql-new-reads-plan.md`, section 12): its stored
/// name; the ranges of its columns after the first, read under each value of the first in
/// turn, the first slot past the last value giving the next (a hop); and the hops it takes at
/// most (`None`: every one) before it gives up, its ids dropped, and the table is scanned. Every
/// conjunct stays in the filter, those its ranges answer too, so that the scan needs nothing
/// more.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Skipped {
    pub(super) index: String,
    pub(super) ranges: Vec<Range>,
    pub(super) budget: Option<u64>,
}

/// A read of several indexes of one table (`docs/sql-new-reads-plan.md`, section 11): its
/// parts, at most `MERGED_INDEXES`, each an index and its ranges; and whether a row is read
/// where every part gives its id (`all`, an `AND`'s) or where any does (an `OR`'s).
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Merged {
    pub(super) parts: Vec<Part>,
    pub(super) all: bool,
}

/// One index's ranges, a part of a [`Merged`] read.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Part {
    pub(super) index: String,
    pub(super) ranges: Vec<Range>,
}

impl Access {
    /// An index's read of `ranges`, as `ids` says, with no fallback.
    pub(super) fn index(index: String, ranges: Vec<Range>, ids: Ids) -> Access {
        Access::Index {
            index,
            ranges,
            ids,
            then: None,
            carry: false,
        }
    }
}

impl fmt::Debug for Access {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Access::Scan => f.write_str("Scan"),
            // `carry` is left out, so that a plan's form is as it was before the
            // ordered-reads plan: what a read does once it gives up, which no test cuts.
            Access::Index {
                index,
                ranges,
                ids,
                then,
                ..
            } => {
                let mut s = f.debug_struct("Index");
                s.field("index", index)
                    .field("ranges", ranges)
                    .field("ids", ids);
                if let Some(then) = then {
                    s.field("then", then);
                }
                s.finish()
            }
            Access::Made {
                index,
                values,
                ids,
                budget,
                ..
            } => {
                let mut s = f.debug_struct("Made");
                s.field("index", index)
                    .field("values", values)
                    .field("ids", ids);
                // Left out where there is none, so that a plan's form is as it was.
                if let Some(budget) = budget {
                    s.field("budget", budget);
                }
                s.finish()
            }
            Access::Merged(merged) => f.debug_tuple("Merged").field(merged).finish(),
            Access::Skipped(skipped) => f.debug_tuple("Skipped").field(skipped).finish(),
        }
    }
}

/// What an ordered read the weighing took does past its budget
/// (`docs/sql-heuristics-plan.md`, section 6): it gives up after `budget` rows read by id,
/// `EXPECTED_TIMES` times the rows it was expected to read, or sooner where the table's
/// length gives a smaller budget (`n / factor`), and reads instead the cheapest read sorted
/// the weighing costed: these ranges of the index of this name, every id sorted, the rows
/// `filter` keeps, the conjuncts those ranges leave. Under a factor a test gives, the
/// budget is that factor's alone, and the fallback is read whenever the read gives up.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Then {
    pub(super) budget: u64,
    pub(super) index: String,
    pub(super) ranges: Vec<Range>,
    pub(super) filter: Option<Bound>,
    /// How many of the node's keys the read in order holds
    /// (`docs/sql-ordered-reads-plan.md`, section 8): every one, or the first of them, the
    /// rows of each run of them sorted by the rest.
    pub(super) held: usize,
}

/// What a plan needs of the row ids an index's ranges give (section 7;
/// `docs/sql-order-limit-plan.md`, section 14). A plan states a need only when
/// something in it has one, and the executor is free where it states none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Ids {
    /// Nothing: the executor reads the rows whichever way is cheaper, and their order is
    /// whichever that gives. A statement with no `ORDER BY` and no `LIMIT`.
    Any,
    /// A sorted set: the rows come in row id order. A statement that sorts, and a
    /// `LIMIT` with no `ORDER BY`, which takes the rows of lowest id.
    Sorted,
    /// The index's order: the rows come in it, each read by its id, and no id is held.
    /// An `ORDER BY` the index holds, with a `LIMIT`: the read stops early, or gives up
    /// past a budget and sorts.
    InIndexOrder,
    /// The index's order reversed, each range last to first and the ranges last to
    /// first: an `ORDER BY ... DESC` the index holds, with a `LIMIT`.
    InReverseOrder,
}

/// A range of an index: the two bounds `tables::Tx::index_range` is given, each a key
/// of the index's first columns.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Range {
    pub(super) from: ops::Bound<Vec<Value>>,
    pub(super) to: ops::Bound<Vec<Value>>,
}

/// A sort key (`docs/sql-order-limit-plan.md`, sections 3 and 4): its value for a
/// row, the collation a TEXT one is compared by, and whether it is `DESC`, the exact
/// reverse of the ascending order.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Key {
    pub(super) value: Bound,
    pub(super) collation: Option<String>,
    pub(super) descending: bool,
}

/// The grouping of an aggregate query (`docs/sql-aggregates-plan.md`, sections 3 to 9
/// and 15): its rows gathered into groups by `keys`, and for each group a group row,
/// the columns of the row it shows and then each aggregate's result. Its `Debug` form
/// leaves out `backward` where it is not set, so that a plan's form is as it was.
#[derive(Clone, PartialEq)]
pub(super) struct Group {
    /// Each key's value for a source row, and a TEXT key's collation; never
    /// `descending`. Two rows are in one group when every key is equal. No key is one
    /// group of every row, there even when no row is.
    pub(super) keys: Vec<Key>,
    /// In the order written: the group row is the shown row's columns, then these.
    pub(super) aggregates: Vec<Aggregate>,
    /// The one `min` or `max` among them whose row a group shows, if there is exactly
    /// one; else a group shows its first row.
    pub(super) shown: Option<usize>,
    /// BOOLEAN or an untyped NULL, over the group row: the groups it makes TRUE are
    /// kept.
    pub(super) having: Option<Bound>,
    /// The groups given last to first (`docs/sql-ordered-reads-plan.md`, section 12): an
    /// `ORDER BY` of every key, all descending, which `proofs::keys` drops.
    pub(super) backward: bool,
    /// Its one group answered from indexes, no row read but those an end shows
    /// (`docs/sql-new-reads-plan.md`, section 9): `None` for the rows read and grouped.
    pub(super) from_index: Option<Box<Answered>>,
    /// Its groups read by hops along an index (`docs/sql-new-reads-plan.md`, section 10):
    /// `None` for the rows read and grouped.
    pub(super) hops: Option<Box<Hops>>,
}

impl fmt::Debug for Group {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = f.debug_struct("Group");
        s.field("keys", &self.keys)
            .field("aggregates", &self.aggregates)
            .field("shown", &self.shown)
            .field("having", &self.having);
        if self.backward {
            s.field("backward", &self.backward);
        }
        // Left out where there is none, so that a plan's form is as it was.
        if let Some(from_index) = &self.from_index {
            s.field("from_index", from_index);
        }
        if let Some(hops) = &self.hops {
            s.field("hops", hops);
        }
        s.finish()
    }
}

/// A grouping with no `GROUP BY` answered from indexes (`docs/sql-new-reads-plan.md`, section
/// 9): for each of its aggregates, in order, where its value comes from.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Answered {
    pub(super) aggregates: Vec<FromIndex>,
}

/// A grouping read by hops along an index (`docs/sql-new-reads-plan.md`, section 10): the
/// index of this name, whose entries in `range` hold `prefix`, the `WHERE`'s single points, in
/// its first columns, and then the keys, the table's columns at `keys`, in the index's order. A
/// hop reads the first entry past the last group's point (the last before it, read backwards),
/// its row by id giving the group's keys; each aggregate is then answered within the group's
/// point; the next hop starts past it. The group shows the row of the aggregate at `shows`, or,
/// with none, the hop's row, its first by id: read backwards, where `first`, the point's first
/// read again (with none named but exact keys, any row of the group gives the same). Where
/// `keyed_alone`, a hop reads no row: its one key, the index's first column, is its entry's
/// value, and the group row nothing else of it (`docs/sql-new-reads-plan.md`, section 14). Past
/// `budget` hops (`None`: none) the groups are
/// dropped and the rows read and grouped; with no sort key and no `DISTINCT`, the hops stop at
/// `stop` groups the `HAVING` keeps.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Hops {
    pub(super) index: String,
    pub(super) prefix: Vec<Value>,
    pub(super) range: Range,
    pub(super) keys: Vec<usize>,
    pub(super) aggregates: Vec<Hopped>,
    pub(super) shows: Option<usize>,
    pub(super) first: bool,
    pub(super) budget: Option<u64>,
    pub(super) stop: Option<u64>,
    pub(super) keyed_alone: bool,
}

/// How an aggregate of a grouping read by hops is answered within its group's point
/// (`docs/sql-new-reads-plan.md`, section 10).
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Hopped {
    /// A count of the point's entries: `count(*)`, or a column's of no NULL.
    Count,
    /// The `min` or `max` of the table's column at `column`, the index's next after the keys:
    /// as an end of section 9, `exact` where a last entry gives its value as its run's first.
    End {
        column: usize,
        max: bool,
        exact: bool,
    },
}

/// An uncorrelated quantified comparison's edges read from an index
/// (`docs/sql-new-reads-plan.md`, section 9): its subquery a bare column of one table, at
/// `column`, its `WHERE` answered whole by `all`, a range of the index of this name whose
/// entries hold `prefix`; whether it has a row, `all`'s first entry; whether a NULL is among
/// them, where `nulls` (its range admits the column's NULLs), the NULL point's; and the least
/// and greatest values, the rows of the first and last entries of `values`, `all` past the
/// column's NULLs. No other row is read.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct EdgesRead {
    pub(super) index: String,
    pub(super) prefix: Vec<Value>,
    pub(super) all: Range,
    pub(super) values: Range,
    pub(super) nulls: bool,
    pub(super) column: usize,
}

/// Where an aggregate answered from an index takes its value (`docs/sql-new-reads-plan.md`,
/// section 9).
#[derive(Debug, Clone, PartialEq)]
pub(super) enum FromIndex {
    /// A count: the entries of `ranges` of the index of this name, which never overlap,
    /// counted; its length where it is read whole.
    Count { index: String, ranges: Vec<Range> },
    /// A `min` or a `max` of the table's column at `column`: the first or the last entry of
    /// `range` of the index of this name, a range past the column's NULLs whose entries hold
    /// `prefix` in the index's first columns, its row read by id; where `shows`, the group
    /// shows the row of the first entry of its value's run (the tied row of the lowest id,
    /// the row `min` and `max` keep), and with no value the first of the NULL point's where
    /// `nulls` (the `WHERE`'s range admits the column's NULLs), else no row; where `exact`, a
    /// `max`'s last entry gives its value as the run's first does, so that it needs no second
    /// search unless it shows its row. With a filter left, `budget`: the range read in its
    /// order until the filter keeps a row, giving up past that many rows by id (or the
    /// executor's budget, the rows a walk of the table reads as cheaply) onto the rows read
    /// and grouped.
    End {
        index: String,
        prefix: Vec<Value>,
        range: Range,
        column: usize,
        max: bool,
        shows: bool,
        exact: bool,
        budget: Option<u64>,
        nulls: bool,
    },
}

/// `LIMIT count OFFSET offset`, settled when the plan is made: the rows from `offset`
/// on, `count` of them at most.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Window {
    pub(super) offset: u64,
    pub(super) count: u64,
}

impl Window {
    /// The rows wanted: how many rows the filter must keep before nothing after them
    /// can be in the window, `offset + count`, saturating.
    pub(super) fn wanted(self) -> u64 {
        self.offset.saturating_add(self.count)
    }
}

/// A result column: its name, its type (`None` for an untyped NULL), and its value.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Output {
    pub(super) name: String,
    pub(super) ty: Option<Type>,
    pub(super) value: Bound,
}

impl fmt::Debug for Plan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.1 {
            Explain::No => self.0.fmt(f),
            Explain::Plan => f.debug_tuple("Explain").field(&self.0).finish(),
            Explain::Estimate => f.debug_tuple("ExplainEstimate").field(&self.0).finish(),
        }
    }
}

/// The text of the plan (`docs/sql-explain-plan.md`, sections 4 to 8): the lines an
/// `EXPLAIN` of its statement gives, joined by a line feed, none after the last; the plan
/// of an `EXPLAIN` is written as the plan of the statement inside, and that of an `EXPLAIN
/// ESTIMATE` with its numbers. It is for reading, and is not promised from version to
/// version.
impl fmt::Display for Plan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let estimates = self.1 == Explain::Estimate;
        f.write_str(&super::explain::lines(&self.0, estimates).join(
            "
",
        ))
    }
}

/// Plans `statement`, whose text is `text`, against `tx`, with the values of `params`;
/// then refuses a value no parameter used.
pub(super) fn plan<C: Connector>(
    tx: &Tx<C>,
    text: &str,
    statement: &Statement,
    params: &Params,
) -> Result<Plan, Error> {
    plan_with(tx, text, statement, params, &Choices::default())
}

/// [`plan`], a join planned by `choices` in place of the planner's: for the tests.
///
/// An `EXPLAIN` is seen through: the statement inside is planned, as it would be alone,
/// and the plan is marked (`docs/sql-explain-plan.md`, section 9).
pub(super) fn plan_with<C: Connector>(
    tx: &Tx<C>,
    text: &str,
    statement: &Statement,
    params: &Params,
    choices: &Choices,
) -> Result<Plan, Error> {
    let (explain, statement) = match statement {
        Statement::Explain {
            estimate: false,
            statement,
        } => (Explain::Plan, &**statement),
        Statement::Explain {
            estimate: true,
            statement,
        } => (Explain::Estimate, &**statement),
        statement => (Explain::No, statement),
    };
    let mut uses = params.uses_of(statement);
    let cx = Cx {
        tx,
        text,
        params,
        choices,
        estimate: explain == Explain::Estimate,
        in_from: false,
    };
    let node = match statement {
        Statement::DropTable(drop) => schema::drop_table(tx, drop),
        Statement::CreateTable(create) => schema::create_table(tx, create),
        Statement::CreateIndex(create) => schema::create_index(tx, create),
        Statement::DropIndex(drop) => schema::drop_index(tx, drop),
        Statement::Analyze(name) => schema::analyze(tx, name.as_ref()),
        Statement::Query(query) => query::query(&cx, query, &mut uses),
        Statement::Insert(insert) => write::insert(&cx, insert, &mut uses),
        Statement::Update(update) => write::update(&cx, update, &mut uses),
        Statement::Delete(delete) => write::delete(&cx, delete, &mut uses),
        Statement::AlterTable(alter) => schema::alter_table(&cx, alter, &mut uses),
        Statement::CreateView(_) => unsupported("CREATE VIEW"),
        Statement::DropView(_) => unsupported("DROP VIEW"),
        Statement::Commit => {
            unsupported("COMMIT: whoever began the transaction commits it, and no statement does")
        }
        Statement::Rollback => unsupported(
            "ROLLBACK: whoever began the transaction rolls it back, and no statement does",
        ),
        // The parser takes the word once: an `EXPLAIN` holds no `EXPLAIN`.
        Statement::Explain { .. } => unsupported("EXPLAIN of an EXPLAIN"),
    }?;
    params.check_used(&uses)?;
    debug_assert!(block::is_finished(&node), "a subquery left bound: {node:?}");
    Ok(Plan(node, explain))
}

/// The query `prepared`, a statement's, bound and given no read
/// (`docs/sql-planner-form-plan.md`, section 13): its blocks, for the tests.
#[cfg(test)]
pub(in crate::sql) fn bound_of<C: Connector>(
    tx: &Tx<C>,
    prepared: &super::Prepared,
) -> Result<Planned, Error> {
    let Statement::Query(query) = &prepared.statement else {
        panic!("a query: {}", prepared.sql);
    };
    let params = Params::new();
    let mut uses = params.uses_of(&prepared.statement);
    let choices = Choices::default();
    let cx = Cx {
        tx,
        text: &prepared.sql,
        params: &params,
        choices: &choices,
        estimate: false,
        in_from: false,
    };
    let grouped = query::check(query)?;
    query::bound(&cx, query, grouped, Around::Nothing(&mut uses))
}

/// The read half of `blocks`, [`bound_of`] `prepared`, by `choices`, for the tests.
#[cfg(test)]
pub(in crate::sql) fn read_of<C: Connector>(
    tx: &Tx<C>,
    prepared: &super::Prepared,
    blocks: block::Blocks,
    choices: &Choices,
) -> Result<Node, Error> {
    let params = Params::new();
    let cx = Cx {
        tx,
        text: &prepared.sql,
        params: &params,
        choices,
        estimate: false,
        in_from: false,
    };
    block::read(&cx, blocks, &mut block::Done::new(), true, false)
}

/// A statement the layer does not run.
fn unsupported(what: &'static str) -> Result<Node, Error> {
    Err(Error::Unsupported { what, span: None })
}
