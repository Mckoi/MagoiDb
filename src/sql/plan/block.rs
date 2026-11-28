//! A query bound and not yet given its reads, and the half of the planner that chooses
//! them (`docs/sql-planner-form-plan.md`, sections 4 to 7).
//!
//! The planner of a query is cut in two. **The bind half** (`query::planned` for one
//! source, `join::planned` for several, `union::planned` for a compound) resolves every
//! name, checks every type and binds every expression, raising every refusal in the order
//! it always has, and gives a [`Block`] for each `SELECT`: its sources, its conjuncts, its
//! items, its grouping and its tail, with no read chosen. **The read half** ([`read`])
//! chooses a block's reads: the pass ([`pass`], empty: the place the rewrites of later
//! stages go), then [`finish`], the reads of every subquery the block holds, then the
//! rewrite of its conditions and its own reads, an index for one source, the order of a
//! join's loops and each table's read. It binds nothing and names no parameter, and fails
//! only where a read of the transaction fails (a join's lengths).
//!
//! **A subquery stays bound** (section 6) until the query around it has been looked at:
//! the binder holds its blocks in its [`Subquery`] (or [`Derived`], in `FROM`), and the
//! read half of the block around it reads them, the outer block's pass before them. One
//! subquery can stand in a block several times under its one number (an alias's value
//! copied where it is named and into a capture, a row subquery's columns): it is read
//! once, the first of its number, and every copy takes that plan.
//!
//! A query on one source and one on several are one form, a block of one source or of
//! several; the read half takes its way by the count, and gives a [`Node::Query`] or a
//! [`Node::Join`], as the planner always has.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::index::{Form, Operand, Template};
use super::join::{self, Conjunct, Joined};
use super::{
    Access, Cx, Derived, Group, Key, Node, Output, Reading, Rows, Source, Union, Window,
    conditions, group, order,
};
use crate::magoi::Connector;
use crate::sql::Error;
use crate::sql::expr::{Bound, Capture, Held, HeldMut, RowColumn, Subquery};

/// One `SELECT` and its tail, bound: every name resolved, every expression a [`Bound`]
/// over the block's row, and no read chosen. It owns everything it names: the binder, its
/// columns and the tree are gone when the read half runs.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) struct Block {
    /// The sources in the order written, and where each one's columns start in the
    /// block's row, which is their columns side by side.
    pub(in crate::sql) sources: Vec<Source>,
    pub(in crate::sql) starts: Vec<usize>,
    /// How each source is joined to those written before it: one `First` for a query on
    /// one source.
    pub(in crate::sql) joined: Vec<Joined>,
    /// Each `ON`'s conjuncts in the order written, then the `WHERE`'s: for one source,
    /// the `WHERE`'s. Each is its filter's top `AND` split, so that their `AND` is the
    /// filter the binder made.
    pub(in crate::sql) conjuncts: Vec<Conjunct>,
    pub(in crate::sql) output: Vec<Output>,
    /// `SELECT DISTINCT`: the collation each result column is compared by.
    pub(in crate::sql) distinct: Option<Vec<Option<String>>>,
    pub(in crate::sql) group: Option<Group>,
    pub(in crate::sql) order: Vec<Key>,
    pub(in crate::sql) window: Option<Window>,
    /// An arm of a compound on one table that neither groups nor is a `SELECT DISTINCT`:
    /// its read gives its rows in row id order (`docs/sql-union-plan.md`, section 5).
    pub(in crate::sql) by_row_id: bool,
}

/// A query bound: one block, or a compound's arms and what is over them.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) enum Blocks {
    One(Box<Block>),
    Compound(Box<Compound>),
}

impl Blocks {
    /// Its result columns: the block's, or the compound's.
    pub(in crate::sql) fn output(&self) -> &[Output] {
        match self {
            Blocks::One(block) => &block.output,
            Blocks::Compound(compound) => &compound.output,
        }
    }
}

/// A compound bound (`docs/sql-union-plan.md`, section 9): what [`Union`] holds, each
/// arm a [`Block`] with no sort key and no window.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) struct Compound {
    pub(in crate::sql) arms: Vec<Block>,
    pub(in crate::sql) once: usize,
    pub(in crate::sql) by: Vec<Option<String>>,
    pub(in crate::sql) output: Vec<Output>,
    pub(in crate::sql) order: Vec<Key>,
    pub(in crate::sql) window: Option<Window>,
}

/// `filter`, a `WHERE` or an `ON` bound, split at its top `AND`, each conjunct pushed to
/// `conjuncts` with `on`, the place of the source whose `ON` it is (`None` for the
/// `WHERE`'s), and the places of the sources it reads, whose columns start at `starts` in
/// the block's row.
pub(super) fn push_conjuncts(
    conjuncts: &mut Vec<Conjunct>,
    filter: Bound,
    on: Option<usize>,
    starts: &[usize],
) {
    for bound in super::index::conjuncts(filter) {
        let reads = conditions::reads_of(&bound, starts);
        conjuncts.push(Conjunct::written(bound, on, reads));
    }
}

/// The numbers of the subqueries whose reads a statement has chosen: each is read once
/// (section 6), which a debug build asserts.
pub(in crate::sql) type Done = BTreeSet<usize>;

/// The reads of `blocks`, chosen in `cx` (section 5): a [`Node::Query`] or a
/// [`Node::Join`] for one block, a [`Node::Union`] for a compound, value for value the plan
/// the planner made before it was cut. `done` is the statement's.
pub(super) fn read<C: Connector>(
    cx: &Cx<'_, C>,
    blocks: Blocks,
    done: &mut Done,
) -> Result<Node, Error> {
    match blocks {
        Blocks::One(block) => read_block(cx, *block, done),
        Blocks::Compound(compound) => read_compound(cx, *compound, done),
    }
}

/// The reads of a compound's arms, each in turn with the choices a subquery takes (an
/// order given and the lengths given are a statement's of one `SELECT`), then of the
/// subqueries of its sort keys, and the [`Node::Union`] of them. Not inlined: it sits
/// under every level of subqueries that are compounds.
#[inline(never)]
fn read_compound<C: Connector>(
    cx: &Cx<'_, C>,
    compound: Compound,
    done: &mut Done,
) -> Result<Node, Error> {
    let choices = cx.choices.for_subqueries();
    let arm_cx = Cx {
        choices: &choices,
        ..*cx
    };
    let Compound {
        arms,
        once,
        by,
        output,
        mut order,
        window,
    } = compound;
    let mut nodes = Vec::with_capacity(arms.len());
    for arm in arms {
        nodes.push(read_block(&arm_cx, arm, done)?);
    }
    let keys = order.iter_mut().map(|k| &mut k.value).collect();
    finish_all(cx, keys, Vec::new(), done, &Seen::default())?;
    Ok(Node::Union(Box::new(Union {
        arms: nodes,
        once,
        by,
        output,
        order,
        window,
    })))
}

/// The reads of one block: the pass, then [`finish`], then its own reads, by the count of
/// its sources. Not inlined, and holding little: it sits under every level of subqueries.
#[inline(never)]
fn read_block<C: Connector>(cx: &Cx<'_, C>, block: Block, done: &mut Done) -> Result<Node, Error> {
    let mut block = pass(block);
    finish(cx, &mut block, done)?;
    if block.sources.len() > 1 {
        return join::read(cx, block);
    }
    Ok(one(cx, block))
}

/// The pass (section 7): between a block's bind half and its [`finish`], the place where
/// the rewrites of later stages go (`docs/remaining_work.md`, section 8: a subquery made a
/// join, a subquery in `FROM` merged into the block around it, a sort or a join proved
/// away). It sees the block's sources and conjuncts with no read chosen, and each subquery
/// in its expressions and its `FROM` still bound, its correlating conjuncts conjuncts and
/// its captures saying what each `Bound::Outer` of it is in this block; the outer block's
/// pass runs before its subqueries', so that it decides first what becomes of them. It
/// does nothing yet.
fn pass(block: Block) -> Block {
    block
}

/// Where a subquery stands among the expressions [`finish_all`] walks.
enum Slot<'a> {
    /// A subquery in `FROM`.
    Derived(&'a mut Derived),
    /// A subquery of an expression, boxed: its plan and its blocks, and whether it is an
    /// `EXISTS`'s.
    Boxed {
        node: &'a mut Node,
        bound: &'a mut Option<Blocks>,
        exists: bool,
    },
    /// A column of a row subquery, one `Arc` its columns share.
    Row(&'a mut RowColumn),
}

/// The plans a walk has finished, by number: for a copy met in the captures of a row
/// subquery, which the walk reaches only once the row subquery is read.
#[derive(Default, Clone)]
struct Seen<'a> {
    nodes: BTreeMap<usize, &'a Node>,
    rows: BTreeMap<usize, Arc<Subquery>>,
}

/// The reads of every subquery `block` holds (section 6): in its items, each conjunct, the
/// keys of its grouping, each aggregate's argument, its `HAVING` and its sort keys, and in
/// `FROM` among its sources; each read with the choices of section 5, its plan put in its
/// `node` and its blocks dropped. Not inlined: it sits under every level of subqueries.
#[inline(never)]
fn finish<C: Connector>(cx: &Cx<'_, C>, block: &mut Block, done: &mut Done) -> Result<(), Error> {
    let Block {
        sources,
        conjuncts,
        output,
        group,
        order,
        ..
    } = block;
    let mut roots: Vec<&mut Bound> = Vec::new();
    roots.extend(output.iter_mut().map(|o| &mut o.value));
    roots.extend(conjuncts.iter_mut().map(|c| &mut c.bound));
    if let Some(group) = group {
        roots.extend(group.keys.iter_mut().map(|k| &mut k.value));
        roots.extend(group.aggregates.iter_mut().filter_map(|a| a.arg.as_mut()));
        roots.extend(group.having.as_mut());
    }
    roots.extend(order.iter_mut().map(|k| &mut k.value));
    let derived = (sources.iter_mut())
        .filter_map(|s| match s {
            Source::Derived(derived) => Some(&mut **derived),
            _ => None,
        })
        .collect();
    finish_all(cx, roots, derived, done, &Seen::default())
}

/// [`finish`] of the expressions of a write, `roots`, in `cx`: an `UPDATE`'s assignments,
/// `WHERE` and sort keys, a `DELETE`'s, or the values of an `INSERT`'s rows, any of which
/// can hold a subquery (section 5, "Writes").
pub(super) fn finish_exprs<C: Connector>(
    cx: &Cx<'_, C>,
    roots: Vec<&mut Bound>,
    done: &mut Done,
) -> Result<(), Error> {
    finish_all(cx, roots, Vec::new(), done, &Seen::default())
}

/// The reads of the subqueries in `roots` and of `derived`, in `cx`. A walk with a list of
/// its own, which does not recurse over an expression: it reaches a subquery through a
/// form's operands and through an alias's value held in a capture, as `Bound::columns`
/// does, and not into a subquery's own expressions, which its read half reaches. Then each
/// subquery in the order of its number, the order the planner read them in before it was
/// cut (a subquery is numbered once bound, after those inside it): an expression's with
/// the choices a subquery takes, one in `FROM` with `cx`'s; the first of a number read,
/// and every other given its plan; an `EXISTS`'s with its items and sort keys left out
/// once its read is chosen ([`existing`]). A plan `before` holds is taken, not read.
fn finish_all<'a, C: Connector>(
    cx: &Cx<'_, C>,
    roots: Vec<&'a mut Bound>,
    derived: Vec<&'a mut Derived>,
    done: &mut Done,
    before: &Seen<'a>,
) -> Result<(), Error> {
    let mut slots: Vec<(usize, Slot<'a>)> = (derived.into_iter())
        .map(|d| (d.id, Slot::Derived(d)))
        .collect();
    let mut stack = roots;
    while let Some(bound) = stack.pop() {
        let exists = matches!(bound, Bound::Exists(_));
        match bound.parts_mut(&mut stack) {
            None => {}
            Some(HeldMut::Subquery(subquery)) => {
                let Subquery {
                    id,
                    node,
                    bound,
                    captures,
                    ..
                } = subquery;
                stack.extend(captures.iter_mut().filter_map(|c| match c {
                    Capture::Alias(value) => Some(value),
                    _ => None,
                }));
                slots.push((
                    *id,
                    Slot::Boxed {
                        node,
                        bound,
                        exists,
                    },
                ));
            }
            Some(HeldMut::Row(element)) => slots.push((element.subquery.id, Slot::Row(element))),
        }
    }
    if slots.is_empty() {
        return Ok(());
    }
    slots.sort_by_key(|(id, _)| *id);
    let choices = cx.choices.for_subqueries();
    let inner = Cx {
        choices: &choices,
        ..*cx
    };
    let mut seen = before.clone();
    let mut slots = slots.into_iter().peekable();
    while let Some((id, first)) = slots.next() {
        let mut others = Vec::new();
        while let Some((_, slot)) = slots.next_if(|(i, _)| *i == id) {
            others.push(slot);
        }
        match first {
            Slot::Derived(derived) => {
                let blocks = derived.bound.take().expect("a subquery in FROM is bound");
                read_once(id, done);
                derived.node = read(cx, blocks, done)?;
            }
            Slot::Boxed {
                node,
                bound,
                exists,
            } => {
                let finished = match seen.nodes.get(&id) {
                    Some(plan) => (*plan).clone(),
                    None => {
                        let blocks = bound.take().expect("a subquery is bound");
                        read_once(id, done);
                        let mut plan = read(&inner, blocks, done)?;
                        if exists {
                            existing(&mut plan);
                        }
                        plan
                    }
                };
                *bound = None;
                for other in others {
                    let Slot::Boxed { node, bound, .. } = other else {
                        unreachable!("one number is one form");
                    };
                    *bound = None;
                    *node = finished.clone();
                }
                *node = finished;
                seen.nodes.insert(id, node);
            }
            Slot::Row(first) => {
                let mut others: Vec<&mut RowColumn> = (others.into_iter())
                    .map(|slot| match slot {
                        Slot::Row(element) => element,
                        _ => unreachable!("one number is one form"),
                    })
                    .collect();
                let arc = match seen.rows.get(&id) {
                    Some(arc) => arc.clone(),
                    None => {
                        // The other columns let go of the plan they share, so that the
                        // first's is its own and is finished in place.
                        let aside = Arc::new(Subquery {
                            id,
                            node: Node::Nothing,
                            bound: None,
                            captures: Vec::new(),
                            span: first.subquery.span,
                        });
                        for other in &mut others {
                            other.subquery = aside.clone();
                        }
                        let subquery = Arc::make_mut(&mut first.subquery);
                        let blocks = subquery.bound.take().expect("a subquery is bound");
                        let captured = (subquery.captures.iter_mut())
                            .filter_map(|c| match c {
                                Capture::Alias(value) => Some(value),
                                _ => None,
                            })
                            .collect();
                        finish_all(cx, captured, Vec::new(), done, &seen)?;
                        read_once(id, done);
                        subquery.node = read(&inner, blocks, done)?;
                        first.subquery.clone()
                    }
                };
                for other in others {
                    other.subquery = arc.clone();
                }
                first.subquery = arc.clone();
                seen.rows.insert(id, arc);
            }
        }
    }
    Ok(())
}

/// Notes that the subquery of number `id` is read, once in a statement.
fn read_once(id: usize, done: &mut Done) {
    let first = done.insert(id);
    debug_assert!(first, "subquery {id} read twice");
}

/// `node`, the plan of a subquery under `EXISTS`, with what it never evaluates left out
/// (`docs/sql-subqueries-plan.md`, assumption 11; `docs/sql-union-plan.md`, section 7):
/// the select items, but a `SELECT DISTINCT`'s, whose rows they decide, and the sort keys,
/// once the read is chosen, which they shape; of a compound its sort keys, and its arms'
/// items by that rule where it has no plain `UNION`.
fn existing(node: &mut Node) {
    match node {
        Node::Query {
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
        } => {
            if distinct.is_none() {
                output.clear();
            }
            order.clear();
        }
        Node::Union(union) => {
            union.order.clear();
            if union.once == 0 {
                union.arms.iter_mut().for_each(existing);
            }
        }
        other => unreachable!("a subquery plans as a query: {other:?}"),
    }
}

/// Whether no subquery anywhere in `node`, a finished plan, holds its blocks still (section
/// 6, "Nothing bound is left"): a walk with lists of its own, which does not recurse.
pub(in crate::sql) fn is_finished(node: &Node) -> bool {
    let mut nodes = vec![node];
    let mut bounds: Vec<&Bound> = Vec::new();
    let mut subqueries: Vec<&Subquery> = Vec::new();
    loop {
        if let Some(subquery) = subqueries.pop() {
            if subquery.bound.is_some() {
                return false;
            }
            bounds.extend(subquery.captures.iter().filter_map(|c| match c {
                Capture::Alias(value) => Some(value),
                _ => None,
            }));
            nodes.push(&subquery.node);
        } else if let Some(bound) = bounds.pop() {
            match bound.parts(&mut bounds) {
                Some(Held::Subquery(subquery)) => subqueries.push(subquery),
                Some(Held::Row(element)) => subqueries.push(&element.subquery),
                None => {}
            }
        } else if let Some(node) = nodes.pop() {
            if !node_parts(node, &mut nodes, &mut bounds, &mut subqueries) {
                return false;
            }
        } else {
            return true;
        }
    }
}

/// Pushes what `node` holds to the lists of [`is_finished`]: its plans, its expressions and
/// the subqueries its made reads' templates hold; false for a subquery in `FROM` that
/// holds its blocks still.
fn node_parts<'a>(
    node: &'a Node,
    nodes: &mut Vec<&'a Node>,
    bounds: &mut Vec<&'a Bound>,
    subqueries: &mut Vec<&'a Subquery>,
) -> bool {
    match node {
        Node::Query {
            source: s,
            access: a,
            filter,
            output,
            order,
            group,
            ..
        } => {
            access_parts(a, subqueries);
            bounds.extend(filter.as_ref());
            tail_parts(output, order, group.as_ref(), bounds);
            source_parts(s, nodes)
        }
        Node::Join {
            steps,
            fills,
            output,
            order,
            group,
            ..
        } => {
            let mut finished = true;
            for step in steps {
                finished &= source_parts(&step.source, nodes);
                match &step.read {
                    Reading::Held {
                        access: a,
                        filter,
                        joining,
                    } => {
                        access_parts(a, subqueries);
                        bounds.extend(filter.as_ref().into_iter().chain(joining.as_ref()));
                    }
                    Reading::Lookup {
                        values,
                        filter,
                        joining,
                        ..
                    } => {
                        template_parts(values, subqueries);
                        bounds.extend(filter.as_ref().into_iter().chain(joining.as_ref()));
                    }
                }
            }
            for fill in fills {
                bounds.extend(fill.before.as_ref().into_iter().chain(fill.after.as_ref()));
            }
            tail_parts(output, order, group.as_ref(), bounds);
            finished
        }
        Node::Union(union) => {
            nodes.extend(&union.arms);
            tail_parts(&union.output, &union.order, None, bounds);
            true
        }
        Node::Insert { rows, .. } => {
            match rows {
                Rows::Values(rows) => bounds.extend(rows.iter().flatten()),
                Rows::Query { query, .. } => nodes.push(query),
            }
            true
        }
        Node::Update {
            access: a,
            filter,
            set,
            order,
            ..
        } => {
            access_parts(a, subqueries);
            bounds.extend(filter.as_ref());
            bounds.extend(set.iter().map(|(_, b)| b));
            bounds.extend(order.iter().map(|k| &k.value));
            true
        }
        Node::Delete {
            access: a,
            filter,
            order,
            ..
        } => {
            access_parts(a, subqueries);
            bounds.extend(filter.as_ref());
            bounds.extend(order.iter().map(|k| &k.value));
            true
        }
        Node::CreateTable { .. }
        | Node::DropTable { .. }
        | Node::CreateIndex { .. }
        | Node::DropIndex { .. }
        | Node::Nothing => true,
    }
}

/// A source's plan, for [`node_parts`]: false for a subquery in `FROM` that holds its
/// blocks still.
fn source_parts<'a>(source: &'a Source, nodes: &mut Vec<&'a Node>) -> bool {
    match source {
        Source::Derived(derived) => {
            nodes.push(&derived.node);
            derived.bound.is_none()
        }
        _ => true,
    }
}

/// The subqueries a read's templates hold, for [`node_parts`].
fn access_parts<'a>(access: &'a Access, subqueries: &mut Vec<&'a Subquery>) {
    if let Access::Made { values, .. } = access {
        template_parts(values, subqueries);
    }
}

/// The subqueries `values`, a made read's templates or a lookup's, hold.
fn template_parts<'a>(values: &'a [Template], subqueries: &mut Vec<&'a Subquery>) {
    fn operand<'a>(operand: &'a Operand, subqueries: &mut Vec<&'a Subquery>) {
        if let Operand::Scalar(subquery) = operand {
            subqueries.push(subquery);
        }
    }
    for template in values {
        match &template.form {
            Form::Gives(_) | Form::Compare { .. } => {}
            Form::Between { low, high, .. } => {
                operand(low, subqueries);
                operand(high, subqueries);
            }
            Form::In(list) => list.iter().for_each(|(o, _)| operand(o, subqueries)),
            Form::Value { value, .. } => operand(value, subqueries),
            Form::Set { subquery, .. }
            | Form::RowSet { subquery, .. }
            | Form::Quantified { subquery, .. } => subqueries.push(subquery),
        }
    }
}

/// The expressions of a query's tail, for [`node_parts`].
fn tail_parts<'a>(
    output: &'a [Output],
    order: &'a [Key],
    group: Option<&'a Group>,
    bounds: &mut Vec<&'a Bound>,
) {
    bounds.extend(output.iter().map(|o| &o.value));
    bounds.extend(order.iter().map(|k| &k.value));
    if let Some(group) = group {
        bounds.extend(group.keys.iter().map(|k| &k.value));
        bounds.extend(group.aggregates.iter().filter_map(|a| a.arg.as_ref()));
        bounds.extend(group.having.as_ref());
    }
}

/// The reads of a block of one source (`docs/index-picking-plan.md`): its conditions
/// rewritten where the choices say (`docs/sql-conditions-plan.md`, section 3), then its
/// read, through an index of a table of the partition, or a scan (a system table, a
/// subquery in `FROM`, every table of the reference). A plain query's read is then fitted
/// to its keys and its window ([`order::access`]); the rows under a grouping or a `SELECT
/// DISTINCT` are read in row id order, and nothing of the tail reaches the read
/// (`docs/sql-aggregates-plan.md`), a `HAVING`'s conjuncts on a key first moved to the
/// `WHERE`; and an arm `by_row_id` reads in row id order.
#[inline(never)]
fn one<C: Connector>(cx: &Cx<'_, C>, block: Block) -> Node {
    let Block {
        sources,
        conjuncts,
        output,
        distinct,
        group,
        order,
        window,
        by_row_id,
        ..
    } = block;
    let source = sources.into_iter().next().expect("a block has a source");
    let collations = cx.tx.db().collations();
    let rewrites = cx.choices.rewrites();
    // A system table has no index, and is always scanned; so is every table of the
    // reference.
    let table = match &source {
        Source::Table(table, _) if !cx.choices.scanned() => Some(table),
        _ => None,
    };
    // The filter the binder made: the conjuncts are its top `AND` split.
    let mut filter = join::and(conjuncts.into_iter().map(|c| c.bound).collect());
    if group.is_some() || distinct.is_some() {
        let mut group = group;
        if rewrites && let Some(group) = &mut group {
            conditions::having(group, &mut filter, source.columns().len());
        }
        let picked = conditions::picked(table, collations, filter, rewrites);
        return Node::Query {
            access: group::in_row_id_order(picked.access),
            filter: picked.filter,
            source,
            output,
            order,
            window,
            group,
            distinct,
        };
    }
    let picked = conditions::picked(table, collations, filter, rewrites);
    let (access, filter, order) = order::access(table, collations, picked, order, window);
    let access = match by_row_id {
        true => group::in_row_id_order(access),
        false => access,
    };
    Node::Query {
        source,
        access,
        filter,
        output,
        order,
        window,
        group: None,
        distinct: None,
    }
}
