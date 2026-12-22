//! A query bound and not yet given its reads, and the half of the planner that chooses
//! them (`docs/sql-planner-form-plan.md`, sections 4 to 7).
//!
//! The planner of a query is cut in two. **The bind half** (`query::planned` for one
//! source, `join::planned` for several, `union::planned` for a compound) resolves every
//! name, checks every type and binds every expression, raising every refusal in the order
//! it always has, and gives a [`Block`] for each `SELECT`: its sources, its conjuncts, its
//! items, its grouping and its tail, with no read chosen. **The read half** ([`read`])
//! chooses a block's reads: the pass ([`pass`], the proofs of `docs/sql-proofs-plan.md`,
//! `proofs.rs`), then [`finish`], the reads of every subquery the block holds, each first
//! left without what its holder does not read, then the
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

use super::choose::Guess;
use super::estimate::{self, Estimate, Note};
use super::index::{Form, Known, Operand, Template};
use super::join::{self, Conjunct, Joined};
use super::proofs::{self, Holder};
use super::sub;
use super::{
    Access, Choices, Cx, Derived, EdgesRead, Fallback, Fill, Group, InOrder, Key, KeysHeld, Node,
    Output, Range, Reading, Rows, Source, Step, Union, Window, conditions, from, group, known,
    numbers, order,
};
use crate::engine::Connector;
use crate::model::tables::{Collations, Type};
use crate::sql::Error;
use crate::sql::expr::{Alike, Bound, By, Capture, Held, HeldMut, RowColumn, Subquery};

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
    /// Whether the order its rows come in reaches a value of what holds it
    /// (`docs/sql-proofs-plan.md`, Implementation notes, the review): it stands in `FROM`
    /// of a block that groups, is a `SELECT DISTINCT` or is so itself
    /// (`proofs::Holder::Ordered`), or is an arm given once of a compound that does not
    /// prove its rows differ in the compound's collations (`proofs::ordered_arms`), or of
    /// a compound so itself. Set before its pass, where the proofs are on: its `DISTINCT`
    /// is then not proved away, and a subquery in its `FROM` keeps its sort keys.
    pub(in crate::sql) ordered: bool,
    /// For each source, whether a merge into the block, which runs for each row, brought it
    /// (`docs/sql-heuristics-plan.md`, section 9), so that stage 6's rule (1) passes over
    /// its read; none where nothing was so merged. Kept in step with the sources by every
    /// later change of them.
    pub(in crate::sql) merged_runs: Vec<bool>,
}

impl Block {
    /// Whether a merge into the block, run for each row, brought its source at `s`.
    pub(in crate::sql) fn merged_run(&self, s: usize) -> bool {
        self.merged_runs.get(s).copied().unwrap_or(false)
    }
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

    /// Whether it and `other` are alike (`docs/sql-proofs-plan.md`, section 4): what
    /// [`alike_blocks`] compares, every expression by [`Bound::alike`].
    #[cfg_attr(not(test), allow(dead_code))]
    pub(in crate::sql) fn alike(&self, other: &Blocks) -> bool {
        let mut work = Alike::default();
        work.blocks.push((self, other));
        work.run()
    }
}

impl Block {
    /// Whether it and `other` are alike, as [`Blocks::alike`] says.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(in crate::sql) fn alike(&self, other: &Block) -> bool {
        let mut work = Alike::default();
        alike_block(self, other, &mut work) && work.run()
    }
}

/// Whether `a` and `b` are alike but for their expressions and the subqueries' blocks
/// they hold, which it pushes to `work` (`docs/sql-proofs-plan.md`, section 4): of one
/// block each, as [`alike_block`] says; of a compound each, their arms pairwise, `once`,
/// `by`, the result's types, sort keys and window.
pub(in crate::sql) fn alike_blocks<'a>(a: &'a Blocks, b: &'a Blocks, work: &mut Alike<'a>) -> bool {
    match (a, b) {
        (Blocks::One(a), Blocks::One(b)) => alike_block(a, b, work),
        (Blocks::Compound(a), Blocks::Compound(b)) => {
            a.arms.len() == b.arms.len()
                && a.once == b.once
                && a.by == b.by
                && a.window == b.window
                && alike_outputs(&a.output, &b.output, work)
                && alike_keys(&a.order, &b.order, work)
                && (a.arms.iter().zip(&b.arms)).all(|(x, y)| alike_block(x, y, work))
        }
        _ => false,
    }
}

/// Whether two blocks are alike but for their expressions, which it pushes to `work`: the
/// same sources (a table of the partition or a system table, with its alias; a subquery
/// in `FROM` is alike nothing), `starts` and `joined`; conjuncts with the same `on`;
/// items of the same types; the same `distinct`; a grouping's keys with their
/// collations, its aggregates of one function, `DISTINCT` and collation, the same shown
/// row and a `HAVING` or none; sort keys with their collations and directions; the same
/// window, `by_row_id` and `ordered`.
fn alike_block<'a>(a: &'a Block, b: &'a Block, work: &mut Alike<'a>) -> bool {
    let sources = a.sources.len() == b.sources.len()
        && (a.sources.iter().zip(&b.sources)).all(|pair| match pair {
            (Source::Table(x, p), Source::Table(y, q)) => x == y && p == q,
            (Source::System(x, p), Source::System(y, q)) => x == y && p == q,
            _ => false,
        });
    if !sources
        || a.starts != b.starts
        || a.joined != b.joined
        || a.distinct != b.distinct
        || a.window != b.window
        || a.by_row_id != b.by_row_id
        || a.ordered != b.ordered
        || a.conjuncts.len() != b.conjuncts.len()
        || (a.conjuncts.iter().zip(&b.conjuncts)).any(|(x, y)| x.on != y.on)
    {
        return false;
    }
    work.bounds
        .extend((a.conjuncts.iter().zip(&b.conjuncts)).map(|(x, y)| (&x.bound, &y.bound)));
    if !alike_outputs(&a.output, &b.output, work) || !alike_keys(&a.order, &b.order, work) {
        return false;
    }
    match (&a.group, &b.group) {
        (None, None) => true,
        (Some(x), Some(y)) => {
            let aggregates = x.aggregates.len() == y.aggregates.len()
                && (x.aggregates.iter().zip(&y.aggregates)).all(|(p, q)| {
                    p.function == q.function
                        && p.distinct == q.distinct
                        && p.collation == q.collation
                        && match (&p.arg, &q.arg) {
                            (None, None) => true,
                            (Some(p), Some(q)) => {
                                work.bounds.push((p, q));
                                true
                            }
                            _ => false,
                        }
                });
            let having = match (&x.having, &y.having) {
                (None, None) => true,
                (Some(p), Some(q)) => {
                    work.bounds.push((p, q));
                    true
                }
                _ => false,
            };
            aggregates
                && having
                && x.shown == y.shown
                && x.backward == y.backward
                && alike_keys(&x.keys, &y.keys, work)
        }
        _ => false,
    }
}

/// Whether two lists of result columns are of one length and the same types, their
/// values pushed to `work`.
fn alike_outputs<'a>(a: &'a [Output], b: &'a [Output], work: &mut Alike<'a>) -> bool {
    if a.len() != b.len() || (a.iter().zip(b)).any(|(x, y)| x.ty != y.ty) {
        return false;
    }
    work.bounds
        .extend((a.iter().zip(b)).map(|(x, y)| (&x.value, &y.value)));
    true
}

/// Whether two lists of sort keys, or of a grouping's keys, are of one length, the same
/// collations and directions, their values pushed to `work`.
fn alike_keys<'a>(a: &'a [Key], b: &'a [Key], work: &mut Alike<'a>) -> bool {
    if a.len() != b.len()
        || (a.iter().zip(b))
            .any(|(x, y)| x.collation != y.collation || x.descending != y.descending)
    {
        return false;
    }
    work.bounds
        .extend((a.iter().zip(b)).map(|(x, y)| (&x.value, &y.value)));
    true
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
/// the planner made before it was cut. `done` is the statement's. `once` says whether the
/// query runs once a statement (`docs/sql-from-merge-plan.md`, section 3): a statement's
/// own, an uncorrelated subquery's and a subquery in `FROM`'s do; a correlated subquery's
/// runs for each row. `estimated` says whether its blocks are estimated
/// (`docs/sql-estimate-plan.md`, section 3): a subquery's always are, a statement's own
/// under `EXPLAIN ESTIMATE` alone, and none where the choices say none may be.
pub(super) fn read<C: Connector>(
    cx: &Cx<'_, C>,
    blocks: Blocks,
    done: &mut Done,
    once: bool,
    estimated: bool,
) -> Result<Node, Error> {
    match blocks {
        Blocks::One(block) => read_block(cx, *block, done, false, once, estimated, None),
        Blocks::Compound(compound) => read_compound(cx, *compound, done, once, estimated),
    }
}

/// [`read`] of `blocks`, a marked subquery's (`docs/sql-subquery-joins-plan.md`, section
/// 3), which runs for each row and is estimated: the copy of its block its read half hands
/// back, where it gives one, put in `marked` by its number `id`. Not inlined: it sits
/// under every level of subqueries.
#[inline(never)]
fn read_marked<C: Connector>(
    cx: &Cx<'_, C>,
    blocks: Blocks,
    done: &mut Done,
    marked: &mut sub::Marked,
    id: usize,
) -> Result<Node, Error> {
    let Blocks::One(block) = blocks else {
        return read(cx, blocks, done, false, true);
    };
    let mut copy = None;
    let node = read_block(cx, *block, done, false, false, true, Some(&mut copy))?;
    if let Some(copy) = copy {
        // Stage 6's rule (1), passing over the reads of the tables a merge into the block
        // brought (`docs/sql-heuristics-plan.md`, section 9).
        let answers = sub::answers_past_merged(&node, &copy);
        marked.copies.push((id, copy, answers));
    }
    Ok(node)
}

/// The reads of a compound's arms, each in turn with the choices a subquery takes (an
/// order given and the lengths given are a statement's of one `SELECT`), then of the
/// subqueries of its sort keys, and the [`Node::Union`] of them. Each arm runs as often as
/// the compound does (`runs_once`), and is estimated where it is. Not inlined: it sits
/// under every level of subqueries that are compounds.
#[inline(never)]
fn read_compound<C: Connector>(
    cx: &Cx<'_, C>,
    compound: Compound,
    done: &mut Done,
    runs_once: bool,
    estimated: bool,
) -> Result<Node, Error> {
    let choices = cx.choices.for_subqueries();
    let arm_cx = Cx {
        choices: &choices,
        ..*cx
    };
    let mut compound = compound;
    proofs::compound(cx.choices, &mut compound, cx.tx.db().collations());
    proofs::ordered_arms(cx.choices, &mut compound);
    // The compound's tail carried into its arms (`docs/sql-ordered-reads-plan.md`, section
    // 11).
    if cx.choices.in_order().arms {
        super::union::tails(&mut compound);
    }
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
        nodes.push(read_block(
            &arm_cx, arm, done, true, runs_once, estimated, None,
        )?);
    }
    let keys = order.iter_mut().map(|k| &mut k.value).collect();
    finish_all(
        cx,
        keys,
        (Vec::new(), Holder::Kept),
        done,
        &Seen::default(),
        None,
    )?;
    let estimate = match estimated && cx.choices.estimates() {
        true => estimate::compound(&nodes, &order, window, runs_once),
        false => Estimate::NONE,
    };
    Ok(Node::Union(Box::new(Union {
        arms: nodes,
        once,
        by,
        output,
        order,
        window,
        estimate,
    })))
}

/// The reads of one block: the pass, then the subqueries it may make joins marked
/// (`docs/sql-subquery-joins-plan.md`, section 3), then [`finish`], then the marked ones
/// decided, then its own reads, by the count of its sources. An `arm` of a compound is
/// marked again, after its pass, to read in row id order by `union::kept`'s rule
/// (`docs/sql-proofs-plan.md`, section 3): one source, no grouping, no `DISTINCT`, which
/// the pass may have made it. Whether the block runs `once` a statement is the pass's to
/// read, and whether it is `estimated` its reads'. Where `copy` is given, the block is a
/// marked subquery's, and its copy as it then is goes there before its own reads. Not
/// inlined, and holding little: it sits under every level of subqueries.
#[inline(never)]
fn read_block<C: Connector>(
    cx: &Cx<'_, C>,
    mut block: Block,
    done: &mut Done,
    arm: bool,
    once: bool,
    estimated: bool,
    copy: Option<&mut Option<Box<Block>>>,
) -> Result<Node, Error> {
    pass(cx.choices, cx.tx.db().collations(), &mut block, arm, once);
    // An arm with a sort key of its own, the compound's tail carried into it, is not read
    // in row id order (`docs/sql-ordered-reads-plan.md`, section 11).
    if arm {
        block.by_row_id = block.sources.len() == 1
            && block.group.is_none()
            && block.distinct.is_none()
            && block.order.is_empty();
    }
    let mut marked = sub::marked(cx.choices, &block);
    finish(cx, &mut block, done, &mut marked)?;
    if !marked.marks.is_empty() {
        sub::decided(cx, &mut block, marked, done)?;
    }
    if let Some(copy) = copy {
        *copy = sub::copy_of(&block);
    }
    let estimated = estimated && cx.choices.estimates();
    // Where the order of the block's rows reaches a value of what holds it, none of the
    // ordered-reads plan's reads is taken (`docs/sql-ordered-reads-plan.md`, section 15): the
    // block reads as before it.
    if block.ordered && cx.choices.in_order() != InOrder::NONE {
        let choices = Choices {
            in_order: Some(InOrder::NONE),
            ..cx.choices.clone()
        };
        let cx = Cx {
            choices: &choices,
            ..*cx
        };
        return read_own(&cx, block, estimated, once);
    }
    read_own(cx, block, estimated, once)
}

/// The reads of `block`, its pass and its subqueries done: a join's, or one source's. Not
/// inlined: it sits under every level of subqueries.
#[inline(never)]
fn read_own<C: Connector>(
    cx: &Cx<'_, C>,
    mut block: Block,
    estimated: bool,
    once: bool,
) -> Result<Node, Error> {
    // Whether this block runs once is known here, whichever block planned the subquery.
    for source in &mut block.sources {
        if let Source::Derived(derived) = source {
            derived.once = once;
        }
    }
    if block.sources.len() > 1 {
        return join::read(cx, block, estimated, once);
    }
    one(cx, block, estimated, once)
}

/// The pass (section 7): between a block's bind half and its [`finish`], the place where
/// the rewrites go (`docs/remaining_work.md`, section 8: a subquery made a join, a
/// subquery in `FROM` merged into the block around it, a sort or a join proved away). It
/// sees the block's sources and conjuncts with no read chosen, and each subquery in its
/// expressions and its `FROM` still bound, its correlating conjuncts conjuncts and its
/// captures saying what each `Bound::Outer` of it is in this block; the outer block's pass
/// runs before its subqueries', so that it decides first what becomes of them. Its rules
/// are `proofs.rs`'s (`docs/sql-proofs-plan.md`, section 3), where `choices` says, and then
/// `from.rs`'s step (`docs/sql-from-merge-plan.md`, section 3): each subquery in its `FROM`
/// merged into it or carried into, told whether the block is an `arm` of a compound and
/// whether it runs `once` a statement. Where the step merged one, the proofs run again on
/// the block as it then is, and the step again, until it merges none: each merge takes a
/// subquery out of the statement. Last, an `ordered` block of one table is marked to read
/// in row id order (`from::mark`). Not inlined, and holding little: it sits under every
/// level of subqueries.
#[inline(never)]
fn pass(choices: &Choices, collations: &Collations, block: &mut Block, arm: bool, once: bool) {
    loop {
        proofs::pass(choices, block);
        if !from::step(choices, collations, block, arm, once) {
            break;
        }
    }
    from::mark(choices, block);
}

/// What a subquery in `FROM` of `block` stands in (`docs/sql-proofs-plan.md`, section 9,
/// assumption 4 and the review): `Ordered` where the order of its rows reaches a value of
/// the block, or of what holds the block (it groups, is a `SELECT DISTINCT` or is
/// `ordered`); else `From` where the block reads it in no order of its own (it has several
/// sources or sort keys of its own); else `Kept`, a sequence alone. [`finish`] reads it of
/// the block as it ends, and the step of `from.rs` of the block as the proofs leave it.
pub(super) fn holder_in_from(block: &Block) -> Holder {
    if block.group.is_some() || block.distinct.is_some() || block.ordered {
        Holder::Ordered
    } else if block.sources.len() > 1 || !block.order.is_empty() {
        Holder::From
    } else {
        Holder::Kept
    }
}

/// Where a subquery stands among the expressions [`finish_all`] walks.
enum Slot<'a> {
    /// A subquery in `FROM`.
    Derived(&'a mut Derived),
    /// A subquery of an expression, boxed: its plan and its blocks, what it stands in,
    /// and whether it runs once a statement (it captures nothing).
    Boxed {
        node: &'a mut Node,
        bound: &'a mut Option<Blocks>,
        holder: Holder,
        once: bool,
        /// Its edges read from an index, set once its plan is finished, and the `By` of the
        /// uncorrelated quantified comparison it stands in, where it does
        /// (`docs/sql-new-reads-plan.md`, section 9).
        edges: (&'a mut Option<Box<EdgesRead>>, Option<By>),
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
/// `node` and its blocks dropped, each estimated; a subquery `marked` read so that it hands
/// back its copy (`docs/sql-subquery-joins-plan.md`, section 3). Not inlined: it sits under
/// every level of subqueries.
#[inline(never)]
fn finish<C: Connector>(
    cx: &Cx<'_, C>,
    block: &mut Block,
    done: &mut Done,
    marked: &mut sub::Marked,
) -> Result<(), Error> {
    let from = holder_in_from(block);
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
    // A subquery in `FROM` read already, a set a subquery was made, is passed over
    // (`docs/sql-subquery-joins-plan.md`, section 12).
    let derived = (sources.iter_mut())
        .filter_map(|s| match s {
            Source::Derived(derived) if derived.bound.is_some() => Some(&mut **derived),
            _ => None,
        })
        .collect();
    let marked = (!marked.marks.is_empty()).then_some(marked);
    finish_all(cx, roots, (derived, from), done, &Seen::default(), marked)
}

/// [`finish`] of the expressions of a write, `roots`, in `cx`: an `UPDATE`'s assignments,
/// `WHERE` and sort keys, a `DELETE`'s, or the values of an `INSERT`'s rows, any of which
/// can hold a subquery (section 5, "Writes").
pub(super) fn finish_exprs<C: Connector>(
    cx: &Cx<'_, C>,
    roots: Vec<&mut Bound>,
    done: &mut Done,
) -> Result<(), Error> {
    finish_all(
        cx,
        roots,
        (Vec::new(), Holder::Kept),
        done,
        &Seen::default(),
        None,
    )
}

/// The reads of the subqueries in `roots` and of `derived`, in `cx`. A walk with a list of
/// its own, which does not recurse over an expression: it reaches a subquery through a
/// form's operands and through an alias's value held in a capture, as `Bound::columns`
/// does, and not into a subquery's own expressions, which its read half reaches. Then each
/// subquery in the order of its number, the order the planner read them in before it was
/// cut (a subquery is numbered once bound, after those inside it): an expression's with
/// the choices a subquery takes, one in `FROM` with `cx`'s; the first of a number read,
/// and every other given its plan; an `EXISTS`'s with its items and sort keys left out
/// once its read is chosen ([`existing`]). A plan `before` holds is taken, not read. Where
/// the choices say, what each one's holder does not read is left out of its blocks
/// before they are read (`docs/sql-proofs-plan.md`, section 9): `derived`'s holder is
/// given beside them, as the block around them reads them. A subquery `marked` is read so
/// that it hands back its copy (`docs/sql-subquery-joins-plan.md`, section 3).
fn finish_all<'a, C: Connector>(
    cx: &Cx<'_, C>,
    roots: Vec<&'a mut Bound>,
    (derived, from): (Vec<&'a mut Derived>, Holder),
    done: &mut Done,
    before: &Seen<'a>,
    mut marked: Option<&mut sub::Marked>,
) -> Result<(), Error> {
    let proofs = cx.choices.proofs();
    let mut slots: Vec<(usize, Slot<'a>)> = (derived.into_iter())
        .map(|d| (d.id, Slot::Derived(d)))
        .collect();
    let mut stack = roots;
    while let Some(bound) = stack.pop() {
        let holder = proofs::holder_of(bound);
        // An uncorrelated quantified comparison's `By`, whose edges an index may give
        // (`docs/sql-new-reads-plan.md`, section 9).
        let quantified = match &*bound {
            Bound::Quantified { rest, .. } if !rest.subquery.is_correlated() => {
                Some(rest.by.clone())
            }
            _ => None,
        };
        match bound.parts_mut(&mut stack) {
            None => {}
            Some(HeldMut::Subquery(subquery)) => {
                let Subquery {
                    id,
                    node,
                    bound,
                    captures,
                    edges,
                    ..
                } = subquery;
                let once = captures.is_empty();
                stack.extend(captures.iter_mut().filter_map(|c| match c {
                    Capture::Alias(value) => Some(value),
                    _ => None,
                }));
                slots.push((
                    *id,
                    Slot::Boxed {
                        node,
                        bound,
                        holder,
                        once,
                        edges: (edges, quantified),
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
                let mut blocks = derived.bound.take().expect("a subquery in FROM is bound");
                if proofs {
                    proofs::unread(&mut blocks, from);
                }
                read_once(id, done);
                // Made once a statement, wherever it stands.
                derived.node = read_derived(cx, blocks, done)?;
            }
            Slot::Boxed {
                node,
                bound,
                holder,
                once,
                edges,
            } => {
                let finished = match seen.nodes.get(&id) {
                    Some(plan) => (*plan).clone(),
                    None => {
                        let mut blocks = bound.take().expect("a subquery is bound");
                        if proofs {
                            proofs::unread(&mut blocks, holder);
                        }
                        read_once(id, done);
                        let mut plan = match marked.as_deref_mut() {
                            Some(marked) if marked.wants(id) => {
                                read_marked(&inner, blocks, done, marked, id)?
                            }
                            _ => read(&inner, blocks, done, once, true)?,
                        };
                        if holder == Holder::Exists {
                            estimate::under_exists(&mut plan);
                            existing(&mut plan);
                        }
                        plan
                    }
                };
                *bound = None;
                let ends = inner.choices.new_reads().ends;
                let collations = cx.tx.db().collations();
                let read_edges = |(edges, by): (&mut Option<Box<EdgesRead>>, Option<By>)| {
                    if let (true, Some(by)) = (ends, by) {
                        *edges = group::edges_read(&finished, &by, collations);
                    }
                };
                for other in others {
                    let Slot::Boxed {
                        node, bound, edges, ..
                    } = other
                    else {
                        unreachable!("one number is one form");
                    };
                    *bound = None;
                    read_edges(edges);
                    *node = finished.clone();
                }
                read_edges(edges);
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
                            edges: None,
                        });
                        for other in &mut others {
                            other.subquery = aside.clone();
                        }
                        let subquery = Arc::make_mut(&mut first.subquery);
                        let once = subquery.captures.is_empty();
                        let blocks = subquery.bound.take().expect("a subquery is bound");
                        let captured = (subquery.captures.iter_mut())
                            .filter_map(|c| match c {
                                Capture::Alias(value) => Some(value),
                                _ => None,
                            })
                            .collect();
                        finish_all(cx, captured, (Vec::new(), Holder::Kept), done, &seen, None)?;
                        read_once(id, done);
                        subquery.node = read(&inner, blocks, done, once, true)?;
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

/// The reads of `blocks`, a subquery in `FROM`'s, with the choices of the block it stands
/// in, `Cx::in_from` set: the lengths a test gives are that block's own sources', which no
/// block inside reads (found by the review of the build: a block of one table took the
/// first of them for its own), and the choices are otherwise the same, so that what they
/// say of the blocks inside (whether one is estimated, merged or dropped) is as it was
/// (the verification of the review's fixes: with the lengths taken out of the choices, it
/// was not). Not inlined, so that `finish_all`'s frame, under every level of subqueries,
/// holds nothing of it.
#[inline(never)]
pub(super) fn read_derived<C: Connector>(
    cx: &Cx<'_, C>,
    blocks: Blocks,
    done: &mut Done,
) -> Result<Node, Error> {
    let cx = Cx {
        in_from: true,
        ..*cx
    };
    read(&cx, blocks, done, true, true)
}

/// Notes that the subquery of number `id` is read, once in a statement.
fn read_once(id: usize, done: &mut Done) {
    let first = done.insert(id);
    debug_assert!(first, "subquery {id} read twice");
}

/// `node`, the plan of a subquery under `EXISTS`, with what it never evaluates left out
/// (`docs/sql-subqueries-plan.md`, assumption 11; `docs/sql-union-plan.md`, section 7):
/// the select items, but a `SELECT DISTINCT`'s, whose rows they decide, and the sort keys,
/// once the read is chosen, which they shape under stage 1's rewrites alone (with the
/// proofs they are gone before the read, and so is a `DISTINCT` or a plain `UNION` where
/// no window is: `proofs::unread`); of a compound its sort keys, and its arms' items by
/// that rule where it has no plain `UNION`.
fn existing(node: &mut Node) {
    match node {
        Node::Query {
            output,
            order,
            distinct,
            access,
            ..
        } => {
            if distinct.is_none() {
                output.clear();
            }
            order.clear();
            // A read that holds the first keys holds none of them once they are cleared
            // (`docs/sql-ordered-reads-plan.md`, section 14); its budget and fallback stand.
            if let Access::Index {
                then: Some(then), ..
            } = access
            {
                then.held = 0;
            }
        }
        Node::Join {
            output,
            order,
            distinct,
            keys_held: None,
            ..
        } => {
            if distinct.is_none() {
                output.clear();
            }
            order.clear();
        }
        // Loops read in their keys' order hold none of them once they are cleared, and keep
        // their budget and fallback (`docs/sql-ordered-reads-plan.md`, section 14).
        Node::Join {
            output,
            order,
            distinct,
            keys_held: Some(held),
            ..
        } => {
            if distinct.is_none() {
                output.clear();
            }
            order.clear();
            held.count = 0;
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
            if !node_parts(node, &mut nodes, &mut bounds, &mut subqueries, true) {
                return false;
            }
        } else {
            return true;
        }
    }
}

/// Pushes what `node` holds to the lists of [`is_finished`]: its plans (a subquery in
/// `FROM`'s where `into_from`; `estimate::subquery_costs` enters none), its expressions and
/// the subqueries its made reads' templates hold; false for a subquery in `FROM` that
/// holds its blocks still.
pub(super) fn node_parts<'a>(
    node: &'a Node,
    nodes: &mut Vec<&'a Node>,
    bounds: &mut Vec<&'a Bound>,
    subqueries: &mut Vec<&'a Subquery>,
    into_from: bool,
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
            access_parts(a, bounds, subqueries);
            bounds.extend(filter.as_ref());
            tail_parts(output, order, group.as_deref(), bounds);
            source_parts(s, nodes, into_from)
        }
        Node::Join {
            steps,
            fills,
            output,
            order,
            group,
            keys_held,
            ..
        } => {
            let mut finished = true;
            for step in steps {
                finished &= source_parts(&step.source, nodes, into_from);
                reading_parts(&step.read, bounds, subqueries);
            }
            for fill in fills {
                bounds.extend(fill.before.as_ref().into_iter().chain(fill.after.as_ref()));
            }
            // A fallback's second list of reads (`docs/sql-ordered-reads-plan.md`, section
            // 16), which holds no source, and no subquery: a debug build asserts it.
            if let Some(held) = keys_held
                && let Fallback::Loops { steps, fills } = &held.fallback
            {
                let from = bounds.len();
                for fell in steps {
                    reading_parts(&fell.read, bounds, subqueries);
                }
                for fill in fills {
                    bounds.extend(fill.before.as_ref().into_iter().chain(fill.after.as_ref()));
                }
                debug_assert!(
                    bounds[from..].iter().all(|b| !b.holds_subquery()),
                    "a fallback's second list holds a subquery"
                );
            }
            tail_parts(output, order, group.as_deref(), bounds);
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
            access_parts(a, bounds, subqueries);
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
            access_parts(a, bounds, subqueries);
            bounds.extend(filter.as_ref());
            bounds.extend(order.iter().map(|k| &k.value));
            true
        }
        Node::CreateTable { .. }
        | Node::DropTable { .. }
        | Node::CreateIndex { .. }
        | Node::DropIndex { .. }
        | Node::Analyze { .. }
        | Node::AlterTable(_)
        | Node::Nothing => true,
    }
}

/// What a step's read holds, for [`node_parts`]: its access's, or its lookup's templates',
/// subqueries, and its filter and joining conjuncts.
fn reading_parts<'a>(
    read: &'a Reading,
    bounds: &mut Vec<&'a Bound>,
    subqueries: &mut Vec<&'a Subquery>,
) {
    match read {
        // A key's values are its equalities' operands, in `joining`.
        Reading::Held {
            access: a,
            filter,
            joining,
            ..
        } => {
            access_parts(a, bounds, subqueries);
            bounds.extend(filter.as_ref().into_iter().chain(joining.as_ref()));
        }
        Reading::Lookup {
            values,
            filter,
            joining,
            ..
        } => {
            template_parts(values, bounds, subqueries);
            bounds.extend(filter.as_ref().into_iter().chain(joining.as_ref()));
        }
    }
}

/// A source's plan, for [`node_parts`], where `into_from`: false for a subquery in `FROM`
/// that holds its blocks still.
fn source_parts<'a>(source: &'a Source, nodes: &mut Vec<&'a Node>, into_from: bool) -> bool {
    match source {
        Source::Derived(derived) if into_from => {
            nodes.push(&derived.node);
            derived.bound.is_none()
        }
        _ => true,
    }
}

/// The columns `source`, a block's one source, reads (`docs/sql-new-reads-plan.md`, section
/// 13): those its read's filters name (its fallback's among them), and its outputs, sort keys
/// and grouping, a subquery's captures among them; set on its [`As`] where they are not every
/// column, and only where `on.0`; and where `on.1`, its read of an index alone where the index
/// gives them (section 14). Not inlined: it sits under every level of subqueries.
#[inline(never)]
pub(super) fn name_one(
    on: (bool, bool),
    source: &mut Source,
    (access, filter): (&Access, Option<&Bound>),
    (output, order, group): (&[Output], &[Key], Option<&Group>),
) {
    if on == (false, false) {
        return;
    }
    let mut bounds = Vec::new();
    let mut subqueries = Vec::new();
    access_parts(access, &mut bounds, &mut subqueries);
    bounds.extend(filter);
    tail_parts(output, order, group, &mut bounds);
    set_named(source, &bounds, (on, read_of(access)));
}

/// The columns the table of an `UPDATE` or a `DELETE`, `source`, reads
/// (`docs/sql-new-reads-plan.md`, section 13): those its read's filters and its sort keys name,
/// and an `UPDATE`'s assigned `values`; set where they are not every column, and only where
/// `on.0`; its read of an index alone where `on.1` and the index gives them.
pub(super) fn name_write(
    on: (bool, bool),
    source: &mut Source,
    (access, filter): (&Access, Option<&Bound>),
    (values, order): (&[&Bound], &[Key]),
) {
    if on == (false, false) {
        return;
    }
    let mut bounds: Vec<&Bound> = values.to_vec();
    let mut subqueries = Vec::new();
    access_parts(access, &mut bounds, &mut subqueries);
    bounds.extend(filter);
    bounds.extend(order.iter().map(|k| &k.value));
    set_named(source, &bounds, (on, read_of(access)));
}

/// Has the statement's own query `node` give its large values by reference
/// (`docs/sql-server-plan.md`, section 7), where it reads one table, with no `DISTINCT`, grouping
/// or compound: those of each BLOB column that its items name bare and nothing else of it names.
/// So a value not in memory reaches no expression, no sort key and no held table. Asked once the
/// block is read, of the statement's query alone.
pub(in crate::sql) fn refer(node: &mut Node) {
    let Node::Query {
        source: Source::Table(table, alias),
        access,
        filter,
        output,
        order,
        group: None,
        distinct: None,
        ..
    } = node
    else {
        return;
    };
    let mut bounds = Vec::new();
    let mut subqueries = Vec::new();
    access_parts(access, &mut bounds, &mut subqueries);
    bounds.extend(filter.as_ref());
    bounds.extend(order.iter().map(|k| &k.value));
    let (items, others): (Vec<&Bound>, Vec<&Bound>) =
        (output.iter().map(|o| &o.value)).partition(|value| matches!(value, Bound::Column(_)));
    bounds.extend(others);
    let read: BTreeSet<usize> = bounds.iter().flat_map(|b| b.columns()).collect();
    let named: BTreeSet<usize> = items.iter().flat_map(|b| b.columns()).collect();
    let referred = (named.difference(&read).copied())
        .filter(|&p| table.columns()[p].ty() == Type::Blob)
        .collect();
    alias.set_referred(referred, table.columns().len());
}

/// The index of a read, and its ranges where they are known before it opens (a made read's
/// are not): for [`super::index::alone`].
type IndexRead<'a> = Option<(&'a str, Option<&'a [Range]>)>;

/// The index an access reads, and its ranges where they are known before it opens (a made
/// read's are not): for [`super::index::alone`].
fn read_of(access: &Access) -> IndexRead<'_> {
    match access {
        Access::Index { index, ranges, .. } => Some((index, Some(ranges))),
        Access::Made { index, .. } => Some((index, None)),
        Access::Scan | Access::Merged(_) | Access::Skipped(_) => None,
    }
}

/// Sets on `source`'s [`As`] the columns of it `bounds` name, where they are not every one
/// and `on.0`, and, where `on.1`, the read of the index of `read` alone where it gives them.
fn set_named(source: &mut Source, bounds: &[&Bound], (on, read): ((bool, bool), IndexRead<'_>)) {
    let width = source.width();
    let named: Vec<usize> = (bounds.iter())
        .flat_map(|b| b.columns())
        .filter(|&p| p < width)
        .collect::<BTreeSet<usize>>()
        .into_iter()
        .collect();
    set_on(source, named, on, read);
}

/// Sets on `source`'s [`As`] the columns `named`, as [`set_named`] says.
fn set_on(
    source: &mut Source,
    named: Vec<usize>,
    (named_on, alone_on): (bool, bool),
    read: IndexRead<'_>,
) {
    let width = source.width();
    if let Source::Table(table, alias) = source {
        let alone = (read.filter(|_| alone_on))
            .and_then(|(index, ranges)| super::index::alone(table, index, ranges, &named));
        alias.set_alone(alone);
        if named_on {
            alias.set_columns((named.len() < width).then_some(named));
        }
    }
}

/// The columns each table of a join's `steps` reads (`docs/sql-new-reads-plan.md`, section 13):
/// those every filter, joining conjunct and fill of the join names, its fallback's among them,
/// its outputs, sort keys and grouping, a subquery's captures among them, and the outer
/// columns a lookup's values take; set on each table's [`As`] where they are not every column,
/// and only where `on.0`; and where `on.1`, each step's read of an index alone where the index
/// gives them (section 14). Not inlined.
#[inline(never)]
pub(super) fn name_join(
    on: (bool, bool),
    steps: &mut [Step],
    (fills, keys_held): (&[Fill], Option<&KeysHeld>),
    (output, order, group): (&[Output], &[Key], Option<&Group>),
) {
    if on == (false, false) {
        return;
    }
    let mut named: BTreeSet<usize> = BTreeSet::new();
    {
        let mut bounds = Vec::new();
        let mut subqueries = Vec::new();
        let mut reads: Vec<&Reading> = steps.iter().map(|s| &s.read).collect();
        let mut all_fills: Vec<&Fill> = fills.iter().collect();
        if let Some(held) = keys_held
            && let Fallback::Loops { steps, fills } = &held.fallback
        {
            reads.extend(steps.iter().map(|f| &f.read));
            all_fills.extend(fills);
        }
        for read in &reads {
            reading_parts(read, &mut bounds, &mut subqueries);
            if let Reading::Lookup { values, .. } = read {
                outer_columns(values, &mut named);
            }
        }
        for fill in all_fills {
            bounds.extend(fill.before.as_ref().into_iter().chain(fill.after.as_ref()));
        }
        tail_parts(output, order, group, &mut bounds);
        named.extend(bounds.iter().flat_map(|b| b.columns()));
    }
    for step in steps {
        let (start, width) = (step.start, step.source.width());
        let own: Vec<usize> = (named.range(start..start + width))
            .map(|p| p - start)
            .collect();
        let read = match &step.read {
            Reading::Held { access, .. } => read_of(access),
            Reading::Lookup { index, .. } => Some((index.as_str(), None)),
        };
        set_on(&mut step.source, own, on, read);
    }
}

/// The bytes a held row of each of `sources`, its columns at `starts`, is priced at
/// (`docs/sql-new-reads-plan.md`, section 13): `ROW_BYTES` times the share of its columns the
/// join names (its `conjuncts`, outputs, sort keys and grouping), no fewer than `NAMED_BYTES`;
/// `ROW_BYTES` where it names every one, as the run holds what it reads. Not inlined.
#[inline(never)]
pub(super) fn row_bytes(
    (sources, starts): (&[Source], &[usize]),
    conjuncts: &[Conjunct],
    (output, order, group): (&[Output], &[Key], Option<&Group>),
) -> Vec<f64> {
    use super::choose::{NAMED_BYTES, ROW_BYTES};
    let mut bounds: Vec<&Bound> = conjuncts.iter().map(|c| &c.bound).collect();
    tail_parts(output, order, group, &mut bounds);
    let named: BTreeSet<usize> = bounds.iter().flat_map(|b| b.columns()).collect();
    (sources.iter().zip(starts))
        .map(|(source, &start)| {
            let width = source.width();
            let count = named.range(start..start + width).count();
            match source {
                Source::Table(..) if count < width => {
                    (ROW_BYTES as f64 * count as f64 / width as f64).max(NAMED_BYTES)
                }
                _ => ROW_BYTES as f64,
            }
        })
        .collect()
}

/// The places in the joined row of the outer columns a lookup's `values` take.
fn outer_columns(values: &[Template], named: &mut BTreeSet<usize>) {
    let operand = |operand: &Operand, named: &mut BTreeSet<usize>| {
        if let Operand::Outer(p) = operand {
            named.insert(*p);
        }
    };
    for template in values {
        match &template.form {
            Form::Compare { value, .. } => {
                named.insert(*value);
            }
            Form::Between { low, high, .. } => {
                operand(low, named);
                operand(high, named);
            }
            Form::In(list) => list.iter().for_each(|(o, _)| operand(o, named)),
            Form::Value { value, .. } => operand(value, named),
            Form::Stem { pattern, .. } => operand(pattern, named),
            Form::Gives(_) | Form::Set { .. } | Form::RowSet { .. } | Form::Quantified { .. } => {}
        }
    }
}

/// The subqueries a read's templates hold, and its fallback's filter
/// (`docs/sql-heuristics-plan.md`, section 6), for [`node_parts`].
fn access_parts<'a>(
    access: &'a Access,
    bounds: &mut Vec<&'a Bound>,
    subqueries: &mut Vec<&'a Subquery>,
) {
    match access {
        Access::Made { values, .. } => template_parts(values, bounds, subqueries),
        Access::Index {
            then: Some(then), ..
        } => bounds.extend(then.filter.as_ref()),
        Access::Index { .. } | Access::Scan | Access::Merged(_) | Access::Skipped(_) => {}
    }
}

/// The subqueries `values`, a made read's templates or a lookup's, hold, and the expressions
/// of the values known from the outer row they hold themselves
/// (`docs/sql-new-reads-plan.md`, section 5); those in the step's `joining` are walked there.
fn template_parts<'a>(
    values: &'a [Template],
    bounds: &mut Vec<&'a Bound>,
    subqueries: &mut Vec<&'a Subquery>,
) {
    let mut operand = |operand: &'a Operand, bounds: &mut Vec<&'a Bound>| match operand {
        Operand::Scalar(subquery) => subqueries.push(subquery),
        Operand::Known(known) => {
            if let Known::Own(bound) = &**known {
                bounds.push(bound);
            }
        }
        Operand::Const(_) | Operand::Outer(_) | Operand::Captured(_) => {}
    };
    let mut held = Vec::new();
    for template in values {
        match &template.form {
            Form::Gives(_) | Form::Compare { .. } => {}
            Form::Between { low, high, .. } => {
                operand(low, bounds);
                operand(high, bounds);
            }
            Form::In(list) => list.iter().for_each(|(o, _)| operand(o, bounds)),
            Form::Value { value, .. } | Form::Stem { pattern: value, .. } => operand(value, bounds),
            Form::Set { subquery, .. }
            | Form::RowSet { subquery, .. }
            | Form::Quantified { subquery, .. } => held.push(&**subquery),
        }
    }
    subqueries.extend(held);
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
/// (`docs/sql-aggregates-plan.md`), but for a grouping read in its keys' order, by hops or
/// answered from an index (`plan/group.rs`), a `HAVING`'s conjuncts on a key first moved to
/// the `WHERE`; and an arm `by_row_id` reads in row id order. Where it is `estimated`, or its
/// grouping may be read by hops and is weighed (`group::hops_weighed`), its source's length is
/// gathered (one `Tx::index_len`, or the length a test gives) and its plan holds its estimate (`docs/sql-estimate-plan.md`, section 5): where it runs `once`
/// a statement, what its uncorrelated subqueries cost, once each, with it (section 7).
#[inline(never)]
fn one<C: Connector>(
    cx: &Cx<'_, C>,
    block: Block,
    estimated: bool,
    once: bool,
) -> Result<Node, Error> {
    // The scope's facts the keys are read through (`docs/sql-ordered-reads-plan.md`, section
    // 3), read before the block is taken apart.
    let facts = known::facts_asked(cx.choices, &block);
    let Block {
        sources,
        conjuncts,
        output,
        distinct,
        group,
        order,
        window,
        by_row_id,
        ordered,
        ..
    } = block;
    let source = sources.into_iter().next().expect("a block has a source");
    let collations = cx.tx.db().collations();
    let rewrites = cx.choices.rewrites();
    // A grouping that may be read by hops gathers its numbers to be weighed
    // (`docs/sql-new-reads-plan.md`, section 10).
    let hops_weighed = match (&source, &group) {
        (Source::Table(table, _), Some(group)) if !cx.choices.scanned() => {
            group::hops_weighed(cx.choices, table, group, source.width())
        }
        _ => false,
    };
    let gathered = match estimated || hops_weighed {
        false => None,
        true => Some(numbers::gather(cx, std::slice::from_ref(&source))?),
    };
    let lengths = gathered.as_ref().map(|n| n.lengths.clone());
    let guess = (gathered.as_ref()).map(|n| {
        let one = std::slice::from_ref(&source);
        Guess::new(one, &[0], &n.lengths, &n.statistics, collations, n.tuning)
    });
    let width = source.width();
    let values = |p: usize| (p < width).then(|| guess.as_ref().map_or(1.0, |g| g.values(p)));
    // A system table has no index, and is always scanned; so is every table of the
    // reference.
    let table = match &source {
        Source::Table(table, _) if !cx.choices.scanned() => Some(table),
        _ => None,
    };
    // What the block's uncorrelated subqueries cost, once each, where it runs once.
    let uncorrelated = match estimated && once {
        true => {
            let mut roots = (conjuncts.iter().map(|c| &c.bound))
                .chain(output.iter().map(|o| &o.value))
                .chain(order.iter().map(|k| &k.value))
                .chain(group.iter().flat_map(group_roots));
            estimate::subquery_costs(&mut roots, false)
                + estimate::derived_costs(std::slice::from_ref(&source))
        }
        false => 0.0,
    };
    // The filter the binder made: the conjuncts are its top `AND` split.
    let mut filter = join::and(conjuncts.into_iter().map(|c| c.bound).collect());
    if group.is_some() || distinct.is_some() {
        let mut group = group;
        if rewrites && let Some(group) = &mut group {
            conditions::having(group, &mut filter, source.columns().len());
        }
        // What is left of the `HAVING`, a list of its own (`docs/sql-filter-order-plan.md`,
        // section 5).
        if let Some(group) = &mut group {
            conditions::having_ordered(group, cx.choices.filter_order());
        }
        let numbers = guess.as_ref().zip(lengths.as_deref());
        // A grouping read in its keys' order (`docs/sql-ordered-reads-plan.md`, section 12):
        // its keys, ascending, constants passed over, each a column of the source.
        let keys = grouped_keys(group.as_ref(), &order, window, distinct.is_some(), width);
        let groups = (keys.as_ref()).map(|(keys, window, having)| conditions::Groups {
            keys,
            window: *window,
            having: *having,
        });
        let alone = cx.choices.new_reads().alone;
        let outside = outside(alone, (&output, &order, group.as_ref()), width);
        let facts = (&facts, outside.as_deref());
        let picked = conditions::picked(cx, table, &source, filter, numbers, None, facts, groups)?;
        let read = picked.read;
        let estimate = match read.is_none() {
            true => Note::NONE,
            false => {
                let tail = estimate::Tail {
                    group: group.as_ref(),
                    distinct: distinct.is_some(),
                    output: &output,
                    order: &order,
                    window,
                };
                let mut estimate = estimate::block(read.kept, read.cost, 0.0, tail, values);
                estimate.pay_once(uncorrelated);
                Note::of(read.gathered, estimate)
            }
        };
        // Taken, the read in its index's order, giving up past its budget onto its fallback;
        // else in row id order.
        let access = match (picked.access, picked.order) {
            (Access::Index { index, ranges, .. }, super::index::Order::Then(then))
                if keys.is_some() =>
            {
                Access::Index {
                    index,
                    ranges,
                    ids: super::Ids::InIndexOrder,
                    then: Some(then),
                    carry: false,
                }
            }
            (access, _) => group::in_row_id_order(access),
        };
        // Its one group answered from indexes (`docs/sql-new-reads-plan.md`, section 9).
        let mut estimate = estimate;
        if let (Some(table), Some(group)) = (table, group.as_mut()) {
            let named: Vec<&Bound> = (output.iter().map(|o| &o.value))
                .chain(order.iter().map(|k| &k.value))
                .collect();
            let filter = picked.filter.as_ref();
            let new_reads = cx.choices.new_reads();
            let weighed = guess.as_ref().map(|g| (g, read.cost));
            let answered = group::answered(
                table, collations, group, &access, filter, &named, width, new_reads, ordered,
                weighed,
            );
            if let (Some(answered), Some(guess), Some(e)) =
                (&answered, &guess, estimate.estimate_mut())
            {
                e.cost = estimate::sound(e.once + group::answered_cost(answered, guess));
            }
            group.from_index = answered;
            // Its groups by hops along an index (section 10), weighed first, over its read's
            // range; their fallback the read as picked, stage 7's in its keys' order among them.
            let sorted = group::in_row_id_order(access.clone());
            let named: Vec<&Bound> = (named.into_iter()).chain(group.having.as_ref()).collect();
            let stop =
                (window.filter(|_| order.is_empty() && distinct.is_none())).map(|w| w.wanted());
            let weighed = guess.as_ref().map(|g| (g, read));
            let hops = group::hops(
                table, collations, group, &sorted, filter, &named, width, new_reads, stop, weighed,
            );
            if let Some((_, Some(cost))) = &hops
                && let Some(e) = estimate.estimate_mut()
            {
                e.cost = estimate::sound(e.once + cost);
            }
            group.hops = hops.map(|(hops, _)| hops);
        }
        let saving = alone_numbers(alone, guess.as_ref(), width);
        let mut source = source;
        let new_reads = cx.choices.new_reads();
        let picked_read = read;
        let read = (&access, picked.filter.as_ref());
        let on = (new_reads.named, new_reads.alone);
        name_one(on, &mut source, read, (&output, &order, group.as_ref()));
        // A read of an index alone saves its rows by id, where the read is made: a plain
        // `SELECT DISTINCT`'s too (the review's second look, 2 December 2026).
        let made = group
            .as_ref()
            .is_none_or(|g| g.from_index.is_none() && g.hops.is_none());
        if made && let Some(e) = estimate.estimate_mut() {
            let saved = alone_saved(&source, &picked_read, saving.as_ref());
            e.cost = estimate::sound((e.cost - saved).max(e.once));
        }
        return Ok(Node::Query {
            access,
            filter: picked.filter,
            source,
            output,
            order,
            window,
            group: group.map(Box::new),
            distinct,
            estimate,
        });
    }
    let numbers = guess.as_ref().zip(lengths.as_deref());
    // The tail of a plain query, its keys and its window, which an index's order can hold
    // (`docs/sql-counts-plan.md`, section 7).
    let tail = window
        .filter(|_| !order.is_empty())
        .map(|w| (&order[..], w));
    let alone = cx.choices.new_reads().alone;
    let outside = outside(alone, (&output, &order, None), width);
    let picked = conditions::picked(
        cx,
        table,
        &source,
        filter,
        numbers,
        tail,
        (&facts, outside.as_deref()),
        None,
    )?;
    let mut read = picked.read;
    let scanned = picked.access == Access::Scan;
    let in_order = cx.choices.in_order();
    let made = (in_order.made, in_order.carried);
    // An index read alone in its order with no `LIMIT` (`docs/sql-new-reads-plan.md`, section
    // 14), but where the order of the rows reaches a value: equal keys come in the index's order.
    // It drops the keys, so the columns it must give are the outputs' alone, not a key's that
    // nothing else names (the review's second look, 2 December 2026).
    let outputs = outside_of(alone, &output, width);
    let in_order_alone = outputs.as_deref().filter(|_| !ordered);
    let (access, filter, order) = order::access(
        table,
        collations,
        picked,
        order,
        window,
        &facts,
        made,
        in_order_alone,
    );
    // A scan the order's index took the place of is that index read whole.
    if !read.is_none() && scanned && access != Access::Scan {
        read.through_whole_index(cx.choices.tuned());
    }
    let access = match by_row_id {
        true => group::in_row_id_order(access),
        false => access,
    };
    // The source named, and its read alone priced, before the estimate is made of the read.
    let saving = alone_numbers(alone, guess.as_ref(), width);
    let column_values: Vec<Option<f64>> = (0..width).map(values).collect();
    let mut source = source;
    let new_reads = cx.choices.new_reads();
    name_one(
        (new_reads.named, new_reads.alone),
        &mut source,
        (&access, filter.as_ref()),
        (&output, &order, None),
    );
    // A read of an index alone saves its rows by id.
    if !read.is_none() {
        read.cost = estimate::sound(read.cost - alone_saved(&source, &read, saving.as_ref()));
    }
    let values = |p: usize| column_values.get(p).copied().flatten();
    let estimate = match read.is_none() {
        true => Note::NONE,
        false => {
            let tail = estimate::Tail {
                group: None,
                distinct: false,
                output: &output,
                order: &order,
                window,
            };
            let mut estimate = estimate::block(read.kept, read.cost, 0.0, tail, values);
            estimate.pay_once(uncorrelated);
            Note::of(read.gathered, estimate)
        }
    };
    Ok(Node::Query {
        source,
        access,
        filter,
        output,
        order,
        window,
        group: None,
        distinct: None,
        estimate,
    })
}

/// The places of the columns of a block's one source, `width` of them, its tail names (its
/// outputs, sort keys and grouping), where a read of an index alone is weighed (`alone`,
/// `docs/sql-new-reads-plan.md`, section 14): the columns it names outside its `WHERE`.
fn outside(
    alone: bool,
    (output, order, group): (&[Output], &[Key], Option<&Group>),
    width: usize,
) -> Option<Vec<usize>> {
    if !alone {
        return None;
    }
    let mut bounds = Vec::new();
    tail_parts(output, order, group, &mut bounds);
    let named: BTreeSet<usize> = (bounds.iter())
        .flat_map(|b| b.columns())
        .filter(|&p| p < width)
        .collect();
    Some(named.into_iter().collect())
}

/// The places of the columns of a block's one source, `width` of them, its `output` names, where
/// `alone` (as [`outside`]): what a read alone in its index's order that drops the sort keys must
/// give ([`order::access`]).
fn outside_of(alone: bool, output: &[Output], width: usize) -> Option<Vec<usize>> {
    outside(alone, (output, &[], None), width)
}

/// What the estimate of a block's one source of `width` columns takes to price a read of an
/// index alone, where it is on and the block is estimated (`guess`): the tuning, the length and
/// each column's values.
type AloneNumbers = (super::Tuning, f64, Vec<f64>);

/// The [`AloneNumbers`] of `guess`, where `alone`.
fn alone_numbers(alone: bool, guess: Option<&Guess<'_>>, width: usize) -> Option<AloneNumbers> {
    let guess = guess.filter(|_| alone)?;
    let values = (0..width).map(|p| guess.values(p)).collect();
    Some((guess.tuning(), guess.length(0), values))
}

/// What `read`, `source`'s, saves where the source is read through an index alone
/// (`docs/sql-new-reads-plan.md`, section 14): its rows by id, but those read all the same; none
/// where the block is not estimated.
fn alone_saved(source: &Source, read: &estimate::Read, numbers: Option<&AloneNumbers>) -> f64 {
    let (Source::Table(table, alias), Some((tuning, length, values))) = (source, numbers) else {
        return 0.0;
    };
    let Some(alone) = alias.alone() else {
        return 0.0;
    };
    let share = super::index::read_alone_rows(table, alone, values[alone.places[0]]);
    super::choose::alone_saving(*tuning, *length, read.gathered.rows, share)
}

/// What a grouping of a block of one source asks of its read
/// (`docs/sql-ordered-reads-plan.md`, section 12): with a `GROUP BY`, a window, no sort key
/// left (`order`), no `SELECT DISTINCT` and its groups not read backwards, its keys,
/// ascending, in the order written, a constant passed over, each a column of the source
/// (`width` of them); the window; and the share of the groups its `HAVING` keeps, a half a
/// conjunct, as the estimate has it. `None` otherwise.
fn grouped_keys(
    group: Option<&Group>,
    order: &[Key],
    window: Option<Window>,
    distinct: bool,
    width: usize,
) -> Option<(Vec<Key>, Window, f64)> {
    let (group, window) = (group?, window?);
    if !order.is_empty() || distinct || group.backward {
        return None;
    }
    let keys: Vec<&Key> = (group.keys.iter())
        .filter(|k| !k.value.is_const())
        .collect();
    let bare = |k: &&Key| matches!(k.value, Bound::Column(p) if p < width);
    if keys.is_empty() || !keys.iter().all(bare) {
        return None;
    }
    let conjuncts = match &group.having {
        None => 0,
        Some(Bound::Logical {
            op: sqlparse::ast::LogicalOp::And,
            operands,
        }) => operands.len(),
        Some(_) => 1,
    };
    let keys = (keys.into_iter())
        .map(|k| Key {
            value: k.value.clone(),
            collation: k.collation.clone(),
            descending: false,
        })
        .collect();
    Some((keys, window, 0.5f64.powi(conjuncts as i32)))
}

/// The expressions of a grouping: its keys, its aggregates' arguments and its `HAVING`.
fn group_roots(group: &Group) -> impl Iterator<Item = &Bound> {
    (group.keys.iter().map(|k| &k.value))
        .chain(group.aggregates.iter().filter_map(|a| a.arg.as_ref()))
        .chain(group.having.as_ref())
}

/// The estimate of a read of one table, `read`, for an `UPDATE` or a `DELETE` under
/// `EXPLAIN ESTIMATE` (`docs/sql-estimate-plan.md`, section 8): what it gathers, and its
/// rows and cost as a block's of no tail but its sort keys and its window; what its
/// `uncorrelated` subqueries cost, once each, and `per_row`, an `UPDATE`'s assignments'
/// correlated subqueries, for each row it writes.
pub(super) fn write_estimate(
    read: estimate::Read,
    order: &[Key],
    window: Option<Window>,
    uncorrelated: f64,
    per_row: f64,
) -> Note {
    if read.is_none() {
        return Note::NONE;
    }
    let tail = estimate::Tail {
        group: None,
        distinct: false,
        output: &[],
        order,
        window,
    };
    let mut estimate = estimate::block(read.kept, read.cost, 0.0, tail, |_| None);
    estimate.pay_once(uncorrelated);
    estimate.cost += estimate.rows * per_row;
    Note::of(read.gathered, estimate)
}
