//! Correlated subqueries made joins (`docs/sql-subquery-joins-plan.md`): a correlated
//! `EXISTS`, `IN`, `NOT EXISTS`, `NOT IN` or scalar aggregate of a block, whose
//! correlation is by equalities, read once as a subquery in `FROM` and joined to the block,
//! where today it is run for each row that reaches it.
//!
//! - **The marks** ([`marked`], section 4's first table): between the block's pass and its
//!   `finish`, each subquery whose form and standing let it be rewritten, read off the
//!   block as bound. A marked subquery's own read half hands back a copy of its block as
//!   it left it ([`copy_of`], section 3), beside its plan.
//! - **The candidates** ([`decided`]): after `finish`, each copy that passes the rest of
//!   section 4, in the order the forms stand in the block; kept as the choices say
//!   ([`Choices::weighed`]), each one applied: **the set** (sections 5 to 7), the subquery
//!   without its correlating equalities giving its keys, each row once, or its aggregates
//!   grouped by them, pushed as a source of the block and joined on those equalities:
//!   `JOIN` for `EXISTS` and `IN`, `LEFT JOIN` and an `IS NULL` for `NOT EXISTS` and `NOT
//!   IN`, `LEFT JOIN` read through the select item for an aggregate.
//! - **Conditions that can fail** (section 11): a subquery with a conjunct that can fail
//!   is no candidate, and a conjunct of the block that can fail placed at the subquery's
//!   table or after it waits for the set.
//! - **Undone** where the set's estimate passes what a held table may hold (section 8), or,
//!   for a select item's subquery of a block of one table with sort keys and a window, where
//!   its price refuses it ([`item_priced`], `docs/sql-rule14-items-plan.md`).
//!
//! Every function is a loop over lists of its own, and those the read half calls are not
//! inlined: they sit under every level of subqueries (section 17).

use std::collections::BTreeMap;

use sqlparse::Span;

use super::block::{self, Block, Blocks, Done};
use super::choose::{Guess, Problem, ROW_BYTES};
use super::from::{self, MERGE_HEIGHT, MERGE_NODES};
use super::index::{self, Operand, Template};
use super::join::{self, Conjunct, Joined, Layout, Place};
use super::numbers::{self, Numbers};
use super::{
    Access, Choices, Cx, Derived, FilterOrder, Group, Key, Node, Output, Reading, Source, Weigh,
    conditions, estimate, known, order,
};
use crate::engine::Connector;
use crate::model::tables::{Collations, Column, Type, Value};
use crate::sql::Error;
use crate::sql::exec::note::{self, Rule};
use crate::sql::expr::func::{AggregateFn, Function};
use crate::sql::expr::{Bound, By, Capture, CompareOp, Held, Placed, Subquery};

/// The form a subquery stands in (section 1, `E`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Form {
    /// `EXISTS (S)`, a whole conjunct of the block's scope.
    Exists,
    /// `NOT EXISTS (S)`, the same.
    NotExists,
    /// `x IN (S)`, the same, `x` a bare column of the block's row or a captured value.
    In,
    /// `x NOT IN (S)`, the same, `x` a bare column never NULL in the block's rows.
    NotIn,
    /// `(S)` as a value, anywhere in a select item.
    Scalar,
}

/// A subquery marked (section 4's first table): its number and its form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Mark {
    pub(super) id: usize,
    pub(super) form: Form,
}

/// The marks of a block, and the copies their reads handed back, by number, each with
/// whether its plan answers its correlation through an index, passing over the tables a
/// merge into it brought (`docs/sql-heuristics-plan.md`, section 9).
#[derive(Debug, Default)]
pub(super) struct Marked {
    pub(super) marks: Vec<Mark>,
    pub(super) copies: Vec<(usize, Box<Block>, bool)>,
}

impl Marked {
    /// Whether the subquery of number `id` is marked: its read hands back its copy.
    pub(super) fn wants(&self, id: usize) -> bool {
        self.marks.iter().any(|m| m.id == id)
    }
}

/// The width of `block`'s row: its sources' columns side by side.
fn width(block: &Block) -> usize {
    match (block.starts.last(), block.sources.last()) {
        (Some(start), Some(source)) => start + source.width(),
        _ => 0,
    }
}

/// The expressions of `block`: its conjuncts, its items, its grouping's keys, arguments and
/// `HAVING`, and its sort keys.
pub(super) fn roots(block: &Block) -> Vec<&Bound> {
    roots_of(block, true)
}

/// [`roots`], its items among them where `items`.
fn roots_of(block: &Block, items: bool) -> Vec<&Bound> {
    let mut roots: Vec<&Bound> = Vec::new();
    roots.extend(block.conjuncts.iter().map(|c| &c.bound));
    if items {
        roots.extend(block.output.iter().map(|o| &o.value));
    }
    if let Some(group) = &block.group {
        roots.extend(group.keys.iter().map(|k| &k.value));
        roots.extend(group.aggregates.iter().filter_map(|a| a.arg.as_ref()));
        roots.extend(group.having.as_ref());
    }
    roots.extend(block.order.iter().map(|k| &k.value));
    roots
}

/// How often each subquery's number stands in `block` (rule 5): in its expressions and in
/// the alias values its subqueries capture. A loop.
fn standings(block: &Block) -> BTreeMap<usize, usize> {
    let mut counts = BTreeMap::new();
    let mut stack = roots(block);
    while let Some(bound) = stack.pop() {
        if let Some(held) = bound.parts(&mut stack) {
            let id = match &held {
                Held::Subquery(subquery) => subquery.id,
                Held::Row(element) => element.subquery.id,
            };
            *counts.entry(id).or_insert(0) += 1;
            stack.extend(held.captures().iter().filter_map(|c| match c {
                Capture::Alias(value) => Some(value),
                _ => None,
            }));
        }
    }
    counts
}

/// A place's order in the loops as written, to compare where two conjuncts are evaluated:
/// before a group's first table, at a table, once a group is finished.
fn place_key(place: Place, spans: &[(usize, usize)]) -> (usize, usize) {
    match place {
        Place::Before(g) => (spans[g].0, 0),
        Place::At(p) => (p, 1),
        Place::Waits(g) => (spans[g].1, 2),
    }
}

/// Each conjunct's place in the loops as written, by [`place_key`].
fn written_places(block: &Block) -> Vec<(usize, usize)> {
    let layout = Layout::of(&block.joined);
    let order = layout.written();
    let mut position = vec![0; order.len()];
    for (p, &w) in order.iter().enumerate() {
        position[w] = p;
    }
    let spans: Vec<(usize, usize)> = (layout.groups.iter())
        .map(|g| {
            let at = g.members.iter().map(|&m| position[m]);
            (at.clone().min().unwrap_or(0), at.max().unwrap_or(0))
        })
        .collect();
    (join::places(&layout, &order, &block.conjuncts).into_iter())
        .map(|place| place_key(place, &spans))
        .collect()
}

/// The subqueries of `block` marked to be rewritten (section 4's first table): with the
/// choices' `weighed()` not `Never` (rule 1), of a block that is not one source with sort
/// keys and a window (rule 14), but where `docs/sql-ordered-reads-plan.md`'s section 13
/// lifts the rule (`InOrder::sorted_blocks`; [`decided`] tells its two cases apart), each
/// correlated (rule 2) and of one block (rule 3), whose
/// number stands once in the block (rule 5), standing as the table of forms says (rule 6);
/// for the four that are conjuncts, with no conjunct of the block that can fail inside a
/// group and placed, in the order written, at its table or after it (rule 13). In the
/// order the forms stand: the conjuncts' list, then the items. Reads the block and changes
/// nothing. Not inlined: it sits under every level of subqueries.
#[inline(never)]
pub(super) fn marked(choices: &Choices, block: &Block) -> Marked {
    let mut marked = Marked::default();
    if choices.weighed() == Weigh::Never || (rule_14(block) && !choices.in_order().sorted_blocks) {
        return marked;
    }
    let eligible = |s: &Subquery| s.is_correlated() && matches!(&s.bound, Some(Blocks::One(_)));
    let r = width(block);
    let layout = Layout::of(&block.joined);
    // The conjunct forms, by their places in the list.
    let mut found: Vec<(Mark, Option<usize>)> = Vec::new();
    let mut not_null: Option<Vec<bool>> = None;
    for (i, c) in block.conjuncts.iter().enumerate() {
        if !layout.inside(c.on).is_empty() {
            continue;
        }
        let (form, subquery) = match &c.bound {
            Bound::Exists(s) => (Form::Exists, s),
            Bound::Not(inner) => match &**inner {
                Bound::Exists(s) => (Form::NotExists, s),
                _ => continue,
            },
            Bound::InSubquery {
                operand,
                subquery,
                negated: false,
                ..
            } => match **operand {
                Bound::Column(p) if p < r => (Form::In, subquery),
                Bound::Outer(_) => (Form::In, subquery),
                _ => continue,
            },
            Bound::InSubquery {
                operand,
                subquery,
                negated: true,
                ..
            } => match **operand {
                Bound::Column(p) if p < r => {
                    let not_null = not_null.get_or_insert_with(|| known::row(block).not_null);
                    if !not_null.get(p).copied().unwrap_or(false) {
                        continue;
                    }
                    (Form::NotIn, subquery)
                }
                _ => continue,
            },
            _ => continue,
        };
        if eligible(subquery) {
            found.push((
                Mark {
                    id: subquery.id,
                    form,
                },
                Some(i),
            ));
        }
    }
    // A scalar subquery anywhere in an item: a walk of its operands.
    let mut stack: Vec<&Bound> = Vec::new();
    for output in &block.output {
        stack.push(&output.value);
        while let Some(bound) = stack.pop() {
            if let Bound::Scalar(s) = bound
                && eligible(s)
            {
                found.push((
                    Mark {
                        id: s.id,
                        form: Form::Scalar,
                    },
                    None,
                ));
                continue;
            }
            let _ = bound.parts(&mut stack);
        }
    }
    if found.is_empty() {
        return marked;
    }
    let counts = standings(block);
    found.retain(|(mark, _)| counts.get(&mark.id) == Some(&1));
    // Rule 13: a conjunct that can fail inside a group cannot wait for a table outside it.
    if found.iter().any(|(_, at)| at.is_some()) {
        let keys = written_places(block);
        let inside: Vec<(usize, usize)> = (block.conjuncts.iter().enumerate())
            .filter(|(_, c)| !layout.inside(c.on).is_empty() && c.bound.fails())
            .map(|(j, _)| keys[j])
            .collect();
        found.retain(|(_, at)| match at {
            Some(i) => inside.iter().all(|&key| key < keys[*i]),
            None => true,
        });
    }
    marked.marks = found.into_iter().map(|(mark, _)| mark).collect();
    marked
}

/// The copy a marked subquery's read half hands back (section 3): `block` as its own pass
/// and its own rewrites left it, before its own reads, where it holds no subquery of an
/// expression and its sources are tables or subqueries in `FROM` read already (rule 4, as
/// section 12 widens it), no conjunct of it can fail (rule 9), it has no window (rule 10)
/// and it is within stage 4's budget (rule 11); else none, and the subquery stays.
/// Measured before it is cloned; the clone holds the plans of its subqueries in `FROM`.
pub(super) fn copy_of(block: &Block) -> Option<Box<Block>> {
    let tables = (block.sources.iter()).all(|s| match s {
        Source::Table(..) | Source::System(..) => true,
        Source::Derived(derived) => derived.bound.is_none(),
    });
    if !tables || block.window.is_some() || block.conjuncts.iter().any(|c| c.bound.fails()) {
        return None;
    }
    let mut nodes = 0;
    for root in roots(block) {
        if root.holds_subquery() || root.height() > MERGE_HEIGHT {
            return None;
        }
        nodes += root.nodes();
        if nodes > MERGE_NODES {
            return None;
        }
    }
    Some(Box::new(block.clone()))
}

/// Where the subquery of number `id` stands in a block: a conjunct, at its place in the
/// list; or a select item, at its place, by the path to it from the item's value.
#[derive(Debug, Clone)]
enum Standing {
    Conjunct(usize),
    Item(usize, Vec<usize>),
}

/// Whether `block` is one rule 14 is of: one source, with sort keys and a window.
fn rule_14(block: &Block) -> bool {
    block.sources.len() == 1 && !block.order.is_empty() && block.window.is_some()
}

/// Under rule 14 lifted (`docs/sql-ordered-reads-plan.md`, section 13), the outer rows a run
/// of a subquery of `block`, a block of one table with sort keys and a window, may be made
/// for, where an index of its table holds every key asked under the columns its ranges
/// over the block's conjuncts fix, read through the scope's facts, within the executor's
/// budget: `EXPECTED_TIMES` times the rows `order::expected` gives, no more than its ranges
/// hold, the least of such reads, by the block's numbers. `None` where the block sorts
/// whatever is done: it groups, is a `SELECT DISTINCT` or is `ordered`, or no index holds
/// the keys within the budget. Not inlined: it sits under every level of subqueries.
#[inline(never)]
fn runs_in_order<C: Connector>(cx: &Cx<'_, C>, block: &Block) -> Result<Option<f64>, Error> {
    if block.group.is_some() || block.distinct.is_some() || block.ordered {
        return Ok(None);
    }
    let (Source::Table(table, _), Some(window)) = (&block.sources[0], block.window) else {
        return Ok(None);
    };
    let collations = cx.tx.db().collations();
    let columns = table.columns();
    let facts = known::facts_asked(cx.choices, block);
    let list: Vec<&Bound> = block.conjuncts.iter().map(|c| &c.bound).collect();
    let candidates = index::candidates(table, 0, collations, &list);
    let keys = &block.order;
    let every = |h: order::Holding| h.count == keys.len() && h.descending.is_some();
    // Each read that holds the keys: the conjuncts its ranges answer, none read whole.
    let mut holders: Vec<Option<&[usize]>> = Vec::new();
    for c in &candidates {
        if let Some(ix) = (table.indexes()).find(|ix| ix.name() == c.index)
            && every(order::held(ix, columns, 0, &c.fixed(), keys, &facts))
        {
            holders.push(Some(&c.walk.answered));
        }
    }
    for ix in (table.indexes()).filter(|ix| index::can_open(ix, columns, collations)) {
        if every(order::held(ix, columns, 0, &[], keys, &facts)) {
            holders.push(None);
        }
    }
    if holders.is_empty() {
        return Ok(None);
    }
    let numbers = numbers::gather(cx, &block.sources)?;
    let guess = Guess::new(
        &block.sources,
        &block.starts,
        &numbers.lengths,
        &numbers.statistics,
        collations,
        numbers.tuning,
    );
    let length = guess.length(0);
    let share =
        |list: &mut dyn Iterator<Item = &Bound>| -> f64 { list.map(|b| guess.share(b)).product() };
    let kept = length * share(&mut list.iter().copied());
    let by_id = super::choose::by_id(guess.tuning(), length);
    let end = window.wanted() as f64;
    let mut least: Option<f64> = None;
    for answered in holders {
        let holds = match answered {
            Some(answered) => length * share(&mut answered.iter().map(|&i| list[i])),
            None => length,
        };
        let (rows, within) = order::expected(holds, kept, end, length, by_id);
        if !within {
            continue;
        }
        let n = (order::expected_times() * rows).min(holds);
        least = Some(least.map_or(n, |l: f64| l.min(n)));
    }
    Ok(least)
}

/// Where the subquery of number `id` stands in `block`.
fn standing(block: &Block, id: usize) -> Option<Standing> {
    for (i, c) in block.conjuncts.iter().enumerate() {
        let held = match &c.bound {
            Bound::Exists(s) => Some(s),
            Bound::Not(inner) => match &**inner {
                Bound::Exists(s) => Some(s),
                _ => None,
            },
            Bound::InSubquery { subquery, .. } => Some(subquery),
            _ => None,
        };
        if held.is_some_and(|s| s.id == id) {
            return Some(Standing::Conjunct(i));
        }
    }
    for (k, output) in block.output.iter().enumerate() {
        if let Some(path) = path_to(&output.value, id) {
            return Some(Standing::Item(k, path));
        }
    }
    None
}

/// The path from `root` to its scalar subquery of number `id`: the place of each operand
/// taken, in the order `Bound::parts` gives them. A loop.
fn path_to(root: &Bound, id: usize) -> Option<Vec<usize>> {
    let mut stack: Vec<(&Bound, Vec<usize>)> = vec![(root, Vec::new())];
    let mut operands = Vec::new();
    while let Some((bound, path)) = stack.pop() {
        if matches!(bound, Bound::Scalar(s) if s.id == id) {
            return Some(path);
        }
        operands.clear();
        let _ = bound.parts(&mut operands);
        for (k, operand) in operands.drain(..).enumerate() {
            let mut next = path.clone();
            next.push(k);
            stack.push((operand, next));
        }
    }
    None
}

/// The expression at `path` from `root`.
fn at_path<'a>(root: &'a mut Bound, path: &[usize]) -> &'a mut Bound {
    let mut bound = root;
    for &k in path {
        let mut operands: Vec<&'a mut Bound> = Vec::new();
        let _ = bound.parts_mut(&mut operands);
        bound = operands.swap_remove(k);
    }
    bound
}

/// The expression at `path` from `root`, read.
fn at_path_ref<'a>(root: &'a Bound, path: &[usize]) -> &'a Bound {
    let mut bound = root;
    for &k in path {
        let mut operands: Vec<&'a Bound> = Vec::new();
        let _ = bound.parts(&mut operands);
        bound = operands.swap_remove(k);
    }
    bound
}

/// The subquery standing at `at` in `block`, and for `IN` and `NOT IN` its operand, `By`
/// and span.
#[allow(clippy::type_complexity)]
fn subquery_at<'a>(
    block: &'a Block,
    at: &Standing,
) -> (&'a Subquery, Option<(&'a Bound, &'a By, Span)>) {
    match at {
        Standing::Conjunct(i) => match &block.conjuncts[*i].bound {
            Bound::Exists(s) => (s, None),
            Bound::Not(inner) => match &**inner {
                Bound::Exists(s) => (s, None),
                other => unreachable!("a marked form: {other:?}"),
            },
            Bound::InSubquery {
                operand,
                subquery,
                by,
                span,
                ..
            } => (subquery, Some((&**operand, by, *span))),
            other => unreachable!("a marked form: {other:?}"),
        },
        Standing::Item(k, path) => match at_path_ref(&block.output[*k].value, path) {
            Bound::Scalar(s) => (s, None),
            other => unreachable!("a marked form: {other:?}"),
        },
    }
}

/// A correlating equality of a copy (section 1): its place in the copy's list, its key's
/// position in the copy's row, its outer value in the block around, its `By`, whether the
/// key stands on the left, and its span.
#[derive(Debug, Clone)]
struct Correlating {
    conjunct: usize,
    key: usize,
    outer: Bound,
    by: By,
    left: bool,
    span: Span,
}

/// An equality of the `ON` a set is joined on: the set's column, the value of the block
/// it equals, by `by`, the set's column on the left where `left`, at `span`.
#[derive(Debug, Clone)]
struct Equality {
    column: usize,
    outer: Bound,
    by: By,
    left: bool,
    span: Span,
}

/// What a candidate becomes (sections 5 to 7): the set's block and its columns, how it is
/// joined, the `ON`'s equalities, the column the `IS NULL` of an anti-join reads, and for
/// an aggregate the item's value over the set's columns.
#[derive(Debug)]
struct Made {
    id: usize,
    form: Form,
    set: Block,
    columns: Vec<Column>,
    joined: Joined,
    equalities: Vec<Equality>,
    /// For an aggregate: the subquery's item, over its own group row, and for each of its
    /// aggregates the set's column it is read from and whether it is a `count`, read
    /// through `coalesce(.., 0)`.
    item: Option<Item>,
    /// The correlating equalities' keys, their positions in the subquery's row, and an
    /// `IN`'s item's, each with the collation its equality compares in, for the rule
    /// widened by statistics (`docs/sql-heuristics-plan.md`, section 8).
    keys: Vec<(usize, Option<String>)>,
    item_key: Option<(usize, Option<String>)>,
}

/// An aggregate's item (section 7): its value over the subquery's group row, the width of
/// the subquery's row, and for each aggregate the set's column it is read from and whether
/// it is a `count`.
type Item = (Bound, usize, Vec<(usize, bool)>);

/// The collation a column compared by `by` is equal in: a TEXT one's, none for a type of
/// one order or an INTEGER against a REAL.
fn collation_of(by: &By) -> Option<String> {
    match by {
        By::Index(collation) => collation.clone(),
        By::Numbers => None,
    }
}

/// The column at `p` of `block`'s row.
fn column_at(block: &Block, p: usize) -> Option<Column> {
    let s = (0..block.sources.len())
        .rev()
        .find(|&s| block.starts[s] <= p)?;
    block.sources[s].columns().get(p - block.starts[s]).cloned()
}

/// A column of a set, named `name`, of `ty`, its TEXT values compared in `collation`.
fn set_column(name: &str, ty: Type, collation: &Option<String>) -> Column {
    let column = Column::new(name, ty);
    match (ty, collation) {
        (Type::Text, Some(collation)) => column.collate(collation),
        _ => column,
    }
}

/// Whether, with the conjuncts at `taken` away, every source of `copy` is reached from the
/// first through conjuncts that read two sources (rule 12). A loop.
fn joined_without(copy: &Block, taken: &[usize]) -> bool {
    let n = copy.sources.len();
    let mut reached = vec![false; n];
    if let Some(first) = reached.first_mut() {
        *first = true;
    }
    loop {
        let mut changed = false;
        for (i, c) in copy.conjuncts.iter().enumerate() {
            if taken.contains(&i) || c.reads.len() < 2 {
                continue;
            }
            if c.reads.iter().any(|&s| reached[s]) && c.reads.iter().any(|&s| !reached[s]) {
                for &s in &c.reads {
                    reached[s] = true;
                }
                changed = true;
            }
        }
        if !changed {
            return reached.iter().all(|&r| r);
        }
    }
}

/// How many captured values `bounds` read. A loop: the copy holds no subquery (rule 4).
fn outers(bounds: Vec<&Bound>) -> usize {
    let mut count = 0;
    let mut stack = bounds;
    while let Some(bound) = stack.pop() {
        if let Bound::Outer(_) = bound {
            count += 1;
        }
        let _ = bound.parts(&mut stack);
    }
    count
}

/// The candidate the copy of the subquery marked `mark` makes, standing at `at` in `block`
/// (section 4's second and third tables): its captures each a column of the block's row or
/// a value it captured (rule 7, and never an aggregate of a grouping's row); every captured
/// value one side of a correlating equality of its scope (rule 8; under `EXISTS` its items,
/// which nothing evaluates, aside), one at least; its sources still joined with those
/// equalities away (rule 12); a scalar in a grouping with no key correlated by a column of
/// the block's row (the review's); and of the shape its form takes. Rules 4, 9, 10 and 11
/// the copy passed when it was handed back.
fn candidate(block: &Block, mark: Mark, at: &Standing, copy: Box<Block>) -> Option<Made> {
    let r = width(block);
    let (subquery, operand) = subquery_at(block, at);
    let outer_of = |j: usize| match subquery.captures.get(j)? {
        Capture::Column(p) if *p < r => Some(Bound::Column(*p)),
        Capture::Outer(k) => Some(Bound::Outer(*k)),
        _ => None,
    };
    if (0..subquery.captures.len()).any(|j| outer_of(j).is_none()) {
        return None;
    }
    let layout = Layout::of(&copy.joined);
    let mut correlating = Vec::new();
    for (i, c) in copy.conjuncts.iter().enumerate() {
        if !layout.inside(c.on).is_empty() {
            continue;
        }
        let Bound::Compare {
            op: CompareOp::Eq,
            left,
            right,
            by,
            span,
        } = &c.bound
        else {
            continue;
        };
        let (key, j, key_left) = match (&**left, &**right) {
            (Bound::Column(k), Bound::Outer(j)) => (*k, *j, true),
            (Bound::Outer(j), Bound::Column(k)) => (*k, *j, false),
            _ => continue,
        };
        correlating.push(Correlating {
            conjunct: i,
            key,
            outer: outer_of(j)?,
            by: by.clone(),
            left: key_left,
            span: *span,
        });
    }
    if correlating.is_empty() {
        return None;
    }
    // A grouping with no key over no row shows one row of NULLs (`exec/group.rs`), where a
    // scalar correlated by values captured further out alone still finds its rows, and the
    // set's `LEFT JOIN` gives NULLs (the review's). One equality on a column of the block's
    // row finds no row in either.
    let no_key = block.group.as_ref().is_some_and(|g| g.keys.is_empty());
    if mark.form == Form::Scalar
        && no_key
        && (correlating.iter()).all(|c| matches!(c.outer, Bound::Outer(_)))
    {
        return None;
    }
    // Rule 8: every captured value is one side of a correlating equality.
    let exists = matches!(mark.form, Form::Exists | Form::NotExists);
    if outers(roots_of(&copy, !exists)) != correlating.len() {
        return None;
    }
    let taken: Vec<usize> = correlating.iter().map(|c| c.conjunct).collect();
    if !joined_without(&copy, &taken) {
        return None;
    }
    match mark.form {
        Form::Exists | Form::NotExists | Form::In | Form::NotIn => {
            set_of(mark, copy, correlating, operand)
        }
        Form::Scalar => grouped_of(mark, copy, correlating),
    }
}

/// The set of a conjunct form (sections 5 and 6): `SELECT DISTINCT [i,] c1, .., cm FROM f
/// WHERE p`, each column distinct in its equality's collation; for a plain subquery, an
/// `IN`'s item a bare column of its row, never NULL there for `NOT IN`.
fn set_of(
    mark: Mark,
    copy: Box<Block>,
    correlating: Vec<Correlating>,
    operand: Option<(&Bound, &By, Span)>,
) -> Option<Made> {
    if copy.group.is_some() || copy.distinct.is_some() {
        return None;
    }
    let mut columns = Vec::new();
    let mut output = Vec::new();
    let mut distinct = Vec::new();
    let mut equalities = Vec::new();
    let mut item = None;
    if let Some((x, by, span)) = operand {
        let [
            Output {
                value: Bound::Column(i),
                ..
            },
        ] = copy.output.as_slice()
        else {
            return None;
        };
        if mark.form == Form::NotIn && !known::row(&copy).not_null.get(*i).copied()? {
            return None;
        }
        item = Some((*i, x.clone(), by.clone(), span));
    }
    let item_key = item.as_ref().map(|(i, _, by, _)| (*i, collation_of(by)));
    let mut push = |key: usize, collation: Option<String>| -> Option<usize> {
        let column = column_at(&copy, key)?;
        let at = columns.len();
        columns.push(set_column(column.name(), column.ty(), &collation));
        output.push(Output {
            name: column.name().to_string(),
            ty: Some(column.ty()),
            value: Bound::Column(key),
        });
        distinct.push(collation);
        Some(at)
    };
    let item_column = match &item {
        Some((i, _, by, _)) => Some(push(*i, collation_of(by))?),
        None => None,
    };
    for c in &correlating {
        let column = push(c.key, collation_of(&c.by))?;
        equalities.push(Equality {
            column,
            outer: c.outer.clone(),
            by: c.by.clone(),
            left: c.left,
            span: c.span,
        });
    }
    if let (Some((_, x, by, span)), Some(column)) = (item, item_column) {
        equalities.push(Equality {
            column,
            outer: x,
            by,
            left: true,
            span,
        });
    }
    let taken: Vec<usize> = correlating.iter().map(|c| c.conjunct).collect();
    let keys = (correlating.iter())
        .map(|c| (c.key, collation_of(&c.by)))
        .collect();
    let Block {
        sources,
        starts,
        joined,
        conjuncts,
        ..
    } = *copy;
    let set = Block {
        sources,
        starts,
        joined,
        conjuncts: (conjuncts.into_iter().enumerate())
            .filter(|(i, _)| !taken.contains(i))
            .map(|(_, c)| c)
            .collect(),
        output,
        distinct: Some(distinct),
        group: None,
        order: Vec::new(),
        window: None,
        by_row_id: false,
        ordered: false,
        merged_runs: Vec::new(),
    };
    let joined = match mark.form {
        Form::NotExists | Form::NotIn => Joined::Left,
        _ => Joined::Inner,
    };
    Some(Made {
        id: mark.id,
        form: mark.form,
        set,
        columns,
        joined,
        equalities,
        item: None,
        keys,
        item_key,
    })
}

/// The set of a scalar aggregate (section 7): `SELECT c1, .., cm, a1, .., ak FROM f WHERE p
/// GROUP BY c1, .., cm`, each key in its equality's collation; for a grouping with no key,
/// no `HAVING` and no `DISTINCT`, whose item reads aggregates and constants alone, each
/// aggregate's argument one that cannot fail and no aggregate one that can fail when its
/// group ends: `count`, `min`, `max` and `avg`, and a `sum` of a bare REAL column. An
/// aggregate's column is typed as its result, its argument's type a bare column's or, for
/// the item that is the aggregate alone, the item's (a departure: the binder's types of
/// other arguments are not kept).
fn grouped_of(mark: Mark, copy: Box<Block>, correlating: Vec<Correlating>) -> Option<Made> {
    let group = copy.group.as_ref()?;
    if !group.keys.is_empty() || group.having.is_some() || copy.distinct.is_some() {
        return None;
    }
    let [
        Output {
            value: item, ty, ..
        },
    ] = copy.output.as_slice()
    else {
        return None;
    };
    let rs = width(&copy);
    // The item reads aggregates and constants alone.
    let mut stack = vec![item];
    while let Some(bound) = stack.pop() {
        if matches!(bound, Bound::Column(p) if *p < rs) {
            return None;
        }
        let _ = bound.parts(&mut stack);
    }
    let mut types = Vec::with_capacity(group.aggregates.len());
    for (j, aggregate) in group.aggregates.iter().enumerate() {
        if aggregate.arg.as_ref().is_some_and(Bound::fails) {
            return None;
        }
        let arg = match &aggregate.arg {
            None => None,
            Some(Bound::Column(p)) => Some(column_at(&copy, *p)?.ty()),
            Some(_) if *item == Bound::Column(rs + j) => *ty,
            Some(_) if matches!(aggregate.function, AggregateFn::Count | AggregateFn::Avg) => None,
            Some(_) => return None,
        };
        let ty = match aggregate.function {
            AggregateFn::Sum if arg != Some(Type::Real) => return None,
            AggregateFn::Sum if !matches!(aggregate.arg, Some(Bound::Column(_))) => return None,
            function => function.result(arg)?,
        };
        types.push(ty);
    }
    let mut columns = Vec::new();
    let mut output = Vec::new();
    let mut keys = Vec::new();
    let mut equalities = Vec::new();
    for c in &correlating {
        let column = column_at(&copy, c.key)?;
        let collation = collation_of(&c.by);
        equalities.push(Equality {
            column: columns.len(),
            outer: c.outer.clone(),
            by: c.by.clone(),
            left: c.left,
            span: c.span,
        });
        columns.push(set_column(column.name(), column.ty(), &collation));
        output.push(Output {
            name: column.name().to_string(),
            ty: Some(column.ty()),
            value: Bound::Column(c.key),
        });
        keys.push(Key {
            value: Bound::Column(c.key),
            collation,
            descending: false,
        });
    }
    let m = columns.len();
    let mut read = Vec::new();
    for (j, (aggregate, ty)) in group.aggregates.iter().zip(types).enumerate() {
        let base = match aggregate.function {
            AggregateFn::Count => "count",
            AggregateFn::Sum => "sum",
            AggregateFn::Avg => "avg",
            AggregateFn::Min => "min",
            AggregateFn::Max => "max",
        };
        let before = (group.aggregates[..j].iter())
            .filter(|a| a.function == aggregate.function)
            .count();
        let name = match before {
            0 => base.to_string(),
            n => format!("{base}_{}", n + 1),
        };
        read.push((m + j, aggregate.function == AggregateFn::Count));
        columns.push(Column::new(&name, ty));
        output.push(Output {
            name,
            ty: Some(ty),
            value: Bound::Column(rs + j),
        });
    }
    let item = item.clone();
    let taken: Vec<usize> = correlating.iter().map(|c| c.conjunct).collect();
    let correlated = (correlating.iter())
        .map(|c| (c.key, collation_of(&c.by)))
        .collect();
    let Block {
        sources,
        starts,
        joined,
        conjuncts,
        group,
        ..
    } = *copy;
    let Group {
        aggregates, shown, ..
    } = group.expect("a grouping");
    let set = Block {
        sources,
        starts,
        joined,
        conjuncts: (conjuncts.into_iter().enumerate())
            .filter(|(i, _)| !taken.contains(i))
            .map(|(_, c)| c)
            .collect(),
        output,
        distinct: None,
        group: Some(Group {
            keys,
            aggregates,
            shown,
            having: None,
            backward: false,
            from_index: None,
            hops: None,
        }),
        order: Vec::new(),
        window: None,
        by_row_id: false,
        ordered: false,
        merged_runs: Vec::new(),
    };
    Some(Made {
        id: mark.id,
        form: mark.form,
        set,
        columns,
        joined: Joined::Left,
        equalities,
        item: Some((item, rs, read)),
        keys: correlated,
        item_key: None,
    })
}

/// What [`apply`] did to a block, for [`undo`]: the source's place, the width its row had
/// and the set's, whether its aggregates' positions moved; the conjunct that held the
/// subquery and its place, where the `ON`'s conjuncts now stand and how many they are, or
/// the item, the path to the subquery in it and the subquery taken out; and the conjuncts
/// given `waits`.
#[derive(Debug)]
struct Applied {
    n: usize,
    r: usize,
    d: usize,
    moved: bool,
    held: Aside,
    at: usize,
    count: usize,
    waited: Vec<usize>,
}

/// What held the subquery, set aside.
#[derive(Debug)]
enum Aside {
    /// The conjunct, and its place in the list.
    Conjunct(Conjunct, usize),
    Item(usize, Vec<usize>, Bound),
}

/// `block`'s aggregates' positions put through `to` (section 8): in its items, its `HAVING`
/// and its sort keys, over its group row. Nothing where it does not group.
fn move_aggregates(block: &mut Block, to: &dyn Fn(usize) -> usize) {
    if block.group.is_none() {
        return;
    }
    for output in &mut block.output {
        output.value.moved(to, None);
    }
    if let Some(having) = block.group.as_mut().and_then(|g| g.having.as_mut()) {
        having.moved(to, None);
    }
    for key in &mut block.order {
        key.value.moved(to, None);
    }
}

/// The candidate `made`, of the subquery standing at `at`, applied to `block` (section 8):
/// the set pushed as a source; the block's aggregates' positions moved past its columns;
/// the `ON`'s equalities in place of the conjunct that held it, an anti-join's `IS NULL`
/// after them, or at the end of the list for an aggregate, whose item reads the set's
/// columns in place of the subquery; and each conjunct of the block's scope that can fail
/// and is placed, in the order written, at the subquery's table or after it, made to wait
/// for the set (section 11).
fn apply(block: &mut Block, made: Made, at: Standing) -> Applied {
    let Made {
        id,
        form,
        set,
        columns,
        joined,
        equalities,
        item,
        ..
    } = made;
    let r = width(block);
    let d = columns.len();
    let n = block.sources.len();
    // Where the order of the block's rows reaches a value, the set is never read first; nor
    // under a `LIMIT` with no sort key, whose rows of one table are those of lowest id
    // (`docs/client/sql.md`, section 4: a departure from section 16, which lets them be
    // others).
    let ordered = block.group.is_some()
        || block.distinct.is_some()
        || block.ordered
        || block.by_row_id
        || (block.window.is_some() && block.order.is_empty());
    let joined = match joined {
        Joined::Inner if ordered => Joined::Cross,
        other => other,
    };
    // The conjuncts that wait, found before anything moves.
    let waiting: Vec<usize> = match &at {
        Standing::Conjunct(i) => {
            let layout = Layout::of(&block.joined);
            let keys = written_places(block);
            (block.conjuncts.iter().enumerate())
                .filter(|(j, c)| {
                    *j != *i
                        && layout.inside(c.on).is_empty()
                        && c.bound.fails()
                        && keys[*j] >= keys[*i]
                })
                .map(|(j, _)| j)
                .collect()
        }
        Standing::Item(..) => Vec::new(),
    };
    let moved = block.group.is_some();
    move_aggregates(block, &|p| if p >= r { p + d } else { p });
    block.sources.push(Source::Derived(Box::new(Derived {
        name: format!("s{id}"),
        columns,
        id,
        node: Node::Nothing,
        once: false,
        bound: Some(Blocks::One(Box::new(set))),
    })));
    block.starts.push(r);
    block.joined.push(joined);
    let on = (joined != Joined::Cross).then_some(n);
    let mut ons: Vec<Conjunct> = Vec::new();
    for e in &equalities {
        let column = Box::new(Bound::Column(r + e.column));
        let outer = Box::new(e.outer.clone());
        let (left, right) = match e.left {
            true => (column, outer),
            false => (outer, column),
        };
        let bound = Bound::Compare {
            op: CompareOp::Eq,
            left,
            right,
            by: e.by.clone(),
            span: e.span,
        };
        let reads = conditions::reads_of(&bound, &block.starts);
        ons.push(Conjunct::written(bound, on, reads));
    }
    if matches!(form, Form::NotExists | Form::NotIn) {
        let column = r + equalities.first().expect("an equality").column;
        let bound = Bound::IsNull {
            operand: Box::new(Bound::Column(column)),
            negated: false,
        };
        ons.push(Conjunct::written(bound, None, vec![n]));
    }
    let count = ons.len();
    let (held, at_list) = match at {
        // In the conjunct's place, or before the first that waits, written before it: a
        // conjunct that waits is evaluated after the `ON`'s conjuncts placed with it, as
        // they come before it in the list (`docs/sql-proofs-plan.md`, section 13), so that
        // it sees only the rows they keep, as it saw only those the subquery kept.
        Standing::Conjunct(i) => {
            let at = waiting
                .iter()
                .copied()
                .filter(|&j| j < i)
                .min()
                .unwrap_or(i);
            let conjunct = block.conjuncts.remove(i);
            for (k, c) in ons.into_iter().enumerate() {
                block.conjuncts.insert(at + k, c);
            }
            (Aside::Conjunct(conjunct, i), at)
        }
        Standing::Item(k, path) => {
            let (value, rs, read) = item.expect("an aggregate's item");
            let values: Vec<Bound> = (read.iter())
                .map(|&(c, count)| {
                    let column = Bound::Column(r + c);
                    match count {
                        false => column,
                        true => Bound::Call {
                            function: Function::Coalesce,
                            args: vec![column, Bound::Const(Value::Integer(0))],
                            by: None,
                            span: span_of(&block.output[k].value, &path),
                        },
                    }
                })
                .collect();
            // Every column of the item is an aggregate's (section 7): no constant goes in.
            let mut value = value;
            let _ = value.placed(&|p| Placed::Value(&values[p - rs]));
            let slot = at_path(&mut block.output[k].value, &path);
            let taken = std::mem::replace(slot, value);
            let at = block.conjuncts.len();
            block.conjuncts.extend(ons);
            (Aside::Item(k, path, taken), at)
        }
    };
    let held_at = match &held {
        Aside::Conjunct(_, i) => Some(*i),
        Aside::Item(..) => None,
    };
    let shift = |j: usize| match held_at {
        Some(i) if j > i => j - 1 + count,
        Some(_) if j >= at_list => j + count,
        _ => j,
    };
    let waited: Vec<usize> = waiting.into_iter().map(shift).collect();
    for &j in &waited {
        block.conjuncts[j].waits.push(n);
    }
    Applied {
        n,
        r,
        d,
        moved,
        held,
        at: at_list,
        count,
        waited,
    }
}

/// The span of the scalar subquery at `path` from `root`: where a `coalesce` made of it
/// stands.
fn span_of(root: &Bound, path: &[usize]) -> Span {
    match at_path_ref(root, path) {
        Bound::Scalar(s) => s.span,
        other => unreachable!("a scalar subquery: {other:?}"),
    }
}

/// `block` put back as it was before `applied` (section 8): the `waits` taken off, the
/// `ON`'s conjuncts removed and the conjunct or the item's subquery put back, the
/// aggregates' positions moved back, and the source popped.
fn undo(block: &mut Block, applied: Applied) {
    let Applied {
        n,
        r,
        d,
        moved,
        held,
        at,
        count,
        waited,
    } = applied;
    for &j in &waited {
        let w = block.conjuncts[j].waits.pop();
        debug_assert_eq!(w, Some(n), "the wait added last");
    }
    block.conjuncts.drain(at..at + count);
    match held {
        Aside::Conjunct(conjunct, i) => block.conjuncts.insert(i, conjunct),
        Aside::Item(k, path, taken) => {
            *at_path(&mut block.output[k].value, &path) = taken;
        }
    }
    if moved {
        move_aggregates(block, &|p| if p >= r + d { p - d } else { p });
    }
    block.sources.pop();
    block.starts.pop();
    block.joined.pop();
}

/// Whether the plan of a subquery, `node`, as `finish` read it, answers a correlating
/// conjunct through an index (section 9): a read of it made from a captured value, at the
/// read of a block of one source or at any step of its join. A read made from a set or a
/// scalar subquery alone does not count.
#[cfg(test)]
pub(in crate::sql) fn answers_correlation(node: &Node) -> bool {
    answers_where(node, &|_| false)
}

/// [`answers_correlation`] of the plan, `node`, of a block, `copy` as its read left it,
/// passing over the reads of the tables a merge into it, run for each row, brought
/// (`docs/sql-heuristics-plan.md`, section 9): so that stage 6 makes the sets it made
/// before the merge. Worked out by `block::read_marked`, which holds both.
pub(super) fn answers_past_merged(node: &Node, copy: &Block) -> bool {
    let merged = |start: usize| {
        (0..copy.sources.len()).any(|s| copy.starts[s] == start && copy.merged_run(s))
    };
    answers_where(node, &merged)
}

/// [`answers_correlation`], passing over the reads of the sources whose start in the row
/// `passed` says.
fn answers_where(node: &Node, passed: &dyn Fn(usize) -> bool) -> bool {
    let captured = |o: &Operand| matches!(o, Operand::Captured(_));
    let made = |values: &[Template]| {
        (values.iter()).any(|t| match &t.form {
            index::Form::Value { value, .. } => captured(value),
            index::Form::Between { low, high, .. } => captured(low) || captured(high),
            index::Form::In(list) => list.iter().any(|(o, _)| captured(o)),
            _ => false,
        })
    };
    match node {
        Node::Query {
            access: Access::Made { values, .. },
            ..
        } => !passed(0) && made(values),
        Node::Join { steps, .. } => steps.iter().any(|step| match &step.read {
            _ if passed(step.start) => false,
            Reading::Held {
                access: Access::Made { values, .. },
                ..
            } => made(values),
            Reading::Lookup { values, .. } => made(values),
            Reading::Held { .. } => false,
        }),
        _ => false,
    }
}

/// Whether the rule keeps the candidate `made`, of the subquery standing at `at` in `block`,
/// whose rows' facts are `facts` (section 9, as step 5's gate decided it, 29 November 2026):
/// where (1) the subquery's plan, as `finish` read it, answers no correlating conjunct
/// through an index; (2) the block can keep more than one row (no key held to constants);
/// and (3) for `EXISTS` and `NOT EXISTS`, the outer columns its equalities read hold a
/// unique set of the block's rows in their collations, so that no answer kept by them would
/// be taken again (section 14), and an `EXISTS` is not under a `LIMIT` with no sort key,
/// whose runs stop early. It reads no number. Where only (1) turns away an aggregate, an
/// `IN` or a `NOT IN`, or only (3)'s key an `EXISTS` or a `NOT EXISTS`, it says so, for
/// the heuristics plan's section 8 to weigh by statistics. Whether the plan `answers` (1)
/// `block::read_marked` worked out, passing over the reads of the tables a merge into the
/// subquery's block brought (`docs/sql-heuristics-plan.md`, section 9). Where the set is
/// `keyed` (`NewReads::rule_keyed` and section 4 of `docs/sql-new-reads-plan.md`, its gate 1)
/// and the block is under no `LIMIT` with no sort key, (1) weighs where it turned away: an
/// aggregate, an `IN` or a `NOT IN` by [`indexed_takes`] with the set priced keyed, and an
/// `EXISTS` or a `NOT EXISTS` so too where (3) keeps it, its key or past [`many_values`].
fn rule_takes(block: &Block, made: &Made, facts: &known::Row, answers: bool, keyed: bool) -> Says {
    if facts.single {
        return Says::No;
    }
    if answers {
        let weighed = keyed && !(block.window.is_some() && block.order.is_empty());
        return match (made.form, weighed) {
            (Form::In | Form::NotIn | Form::Scalar, false) => Says::Indexed,
            (Form::In | Form::NotIn | Form::Scalar, true) => Says::Keyed { many: false },
            (Form::Exists | Form::NotExists, false) => Says::No,
            (Form::Exists | Form::NotExists, true) => match exists_takes(block, made, facts) {
                Says::Yes => Says::Keyed { many: false },
                Says::NoKey => Says::Keyed { many: true },
                says => says,
            },
        };
    }
    match made.form {
        Form::Exists | Form::NotExists => exists_takes(block, made, facts),
        Form::In | Form::NotIn | Form::Scalar => Says::Yes,
    }
}

/// [`rule_takes`]' check (3) of an `EXISTS` or a `NOT EXISTS`: `No` under a `LIMIT` with no
/// sort key for an `EXISTS`, `Yes` where its outer columns are a key, else `NoKey`.
fn exists_takes(block: &Block, made: &Made, facts: &known::Row) -> Says {
    if made.form == Form::Exists && block.window.is_some() && block.order.is_empty() {
        return Says::No;
    }
    let outer: Vec<(usize, Option<String>)> = (made.equalities.iter())
        .filter_map(|e| match e.outer {
            Bound::Column(p) => Some((p, collation_of(&e.by))),
            _ => None,
        })
        .collect();
    let key = (facts.unique.iter()).any(|set| {
        !set.is_empty()
            && (set.iter())
                .all(|(p, collation)| (outer.iter()).any(|(q, by)| q == p && by == collation))
    });
    match key {
        true => Says::Yes,
        false => Says::NoKey,
    }
}

/// What [`rule_takes`] says of a candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Says {
    Yes,
    No,
    /// Turned away by check (1) alone: an aggregate, an `IN` or a `NOT IN` an index of the
    /// subquery answers the correlation of (`docs/sql-heuristics-plan.md`, section 8 (a)).
    Indexed,
    /// Turned away by check (3)'s key alone: an `EXISTS` or a `NOT EXISTS` (section 8 (b)).
    NoKey,
    /// Check (1) weighed with the set keyed (gate 1 of `docs/sql-new-reads-plan.md`):
    /// [`indexed_takes`] priced keyed, and with `many` [`many_values`] besides.
    Keyed {
        many: bool,
    },
}

/// How many values an `EXISTS`'s or a `NOT EXISTS`'s outer columns must have, by the
/// statistics of an index of their table, for the rule to make a set where they are no key
/// (`docs/sql-heuristics-plan.md`, section 8 (b)): the answers a correlated subquery keeps
/// (`KEPT_RUNS`), past which nearly every outer row runs it; the user's decision at its gate
/// 2 (30 November 2026), where it was built at four times that: at 2,000 values the runs
/// were 8 times the set.
pub(in crate::sql) const MANY_VALUES: f64 = crate::sql::exec::subquery::KEPT_RUNS as f64;

/// How many times the rows it reads making a set costs, for section 8 (a) of the
/// heuristics plan: its one read and its `DISTINCT` or grouping, measured at some twice the
/// rows it reads under a `LIMIT` (`IN` and `NOT IN` at 1,000 x 100, where pricing its read
/// once took a set the runs beat 1.6 and 3.3 times); the user's decision at its gate 2 (30
/// November 2026).
pub(in crate::sql) const SET_MAKING: f64 = 2.0;

/// The outer rows a run of the subquery standing at `at` in `block` is made for
/// (`docs/sql-heuristics-plan.md`, section 8), the block's sources' `numbers` given: in a
/// conjunct, the block's estimate of the rows reaching it (its rows with every conjunct
/// over the share of it and of those after it in `order`: in the order evaluated, those
/// that cannot fail at its place go before it, `docs/sql-filter-order-plan.md`, though the
/// list is ordered only after this is asked), under a window with no sort key, grouping
/// or `SELECT DISTINCT` no more than the window's end over that share, and no more than the
/// rows a step of its loops gives, its outer rows times the rows its read gathers (a read
/// answers its conjuncts by statistics, a count or a unique key, not by their shares: the
/// review's); in a select item, the rows the items are made for: the block's rows past its
/// grouping and window, or under a `SELECT DISTINCT` past its grouping and `HAVING`, before
/// its rows are made distinct and cut.
fn runs_for(
    block: &Block,
    at: &Standing,
    (numbers, collations): (&Numbers, &Collations),
    order: FilterOrder,
) -> f64 {
    let Standing::Conjunct(i) = at else {
        return item_rows(block, numbers, collations).1;
    };
    let layout = Layout::of(&block.joined);
    let problem = Problem::new(
        &block.sources,
        &block.starts,
        &layout,
        &block.conjuncts,
        numbers,
        collations,
        vec![None; block.sources.len()],
    );
    let loops = problem.order();
    let costing = problem.costed_as(&loops, None);
    let places = (order == FilterOrder::CannotFailFirst).then(|| written_places(block));
    let after: f64 = (block.conjuncts.iter().enumerate().skip(*i))
        .filter(|(j, c)| match &places {
            Some(places) => *j == *i || c.bound.fails() || places[*j] != places[*i],
            None => true,
        })
        .map(|(_, c)| problem.guess().share(&c.bound))
        .product();
    let after = after.max(f64::MIN_POSITIVE);
    let plain = block.order.is_empty() && block.group.is_none() && block.distinct.is_none();
    let rows = match block.window {
        Some(window) if plain => costing.rows.min(window.wanted() as f64),
        _ => costing.rows,
    };
    let reached = (costing.steps.iter())
        .map(|(outer, step)| outer * step.gathered)
        .fold(1.0, f64::max);
    (rows / after).min(reached)
}

/// The rows `block` keeps, which reach a select item's join before its tail, and the rows its
/// items are made for ([`runs_for`] of a select item: its rows past its grouping and window,
/// or under a `SELECT DISTINCT` past its grouping and `HAVING`), its sources' `numbers` given.
/// Not inlined: its problem sits under every level of subqueries, through [`item_priced`] and
/// [`runs_for`].
#[inline(never)]
fn item_rows(block: &Block, numbers: &Numbers, collations: &Collations) -> (f64, f64) {
    let layout = Layout::of(&block.joined);
    let problem = Problem::new(
        &block.sources,
        &block.starts,
        &layout,
        &block.conjuncts,
        numbers,
        collations,
        vec![None; block.sources.len()],
    );
    let loops = problem.order();
    let costing = problem.costed_as(&loops, None);
    let tail = estimate::Tail {
        group: block.group.as_ref(),
        distinct: false,
        output: &block.output,
        order: &block.order,
        window: block.window.filter(|_| block.distinct.is_none()),
    };
    let r = width(block);
    let values = |p| (p < r).then(|| problem.guess().values(p));
    let made_for = estimate::block(costing.rows, costing.cost, costing.whole, tail, values).rows;
    (costing.rows, made_for)
}

/// How many times its read a select item's set is priced at to make, in [`ItemPrice::keeps`]
/// alone (`docs/sql-rule14-items-plan.md`, section 3): step 1 measured the set of a count
/// grouped by a column of 10,000 and 100,000 rows at 3.2 to 3.4 times its read, and a price
/// of `SET_MAKING`'s 2 kept a join from a count of 3.4 that won from 6.5 to 7; the user's
/// decision at its gate 1 (5 December 2026), `SET_MAKING` left at 2 everywhere else.
pub(in crate::sql) const ITEM_SET_MAKING: f64 = 4.0;

/// Where a select item's set of rule 14's block is priced, and so the rows its probes are
/// made for, `K` (`docs/sql-rule14-items-plan.md`, section 3, and its gate 1's criterion 4).
#[derive(Debug, Clone, Copy, PartialEq)]
enum Probes {
    /// The block sorts whatever is done: the rows it keeps, each probed before the sort.
    Kept,
    /// An index holds its keys within the budget: the rows the read in order may read, the
    /// `n` of [`runs_in_order`].
    Read(f64),
}

/// The numbers a select item's price takes before its set is applied
/// (`docs/sql-rule14-items-plan.md`, section 3).
#[derive(Debug, Clone, Copy)]
struct ItemPrice {
    /// `K`, the rows a probe of the set is made for, as [`Probes`] says.
    probes: f64,
    /// `W`, the rows the block's items are made for: the window's rows.
    made_for: f64,
    /// `R`, a run's estimated cost, of the subquery's own plan.
    run: f64,
}

impl ItemPrice {
    /// Whether the join of a set estimated at `set`, `S` its rows and `C` its cost, is kept:
    /// `ITEM_SET_MAKING · C + KEY · S · L + HOLD · S + K · (KEY · L + TRY) <= W · R`, `L` the
    /// logarithm of `S` floored at one row. Where any number is not estimated (a NaN), it is
    /// not priced: kept, as the rule says.
    fn keeps(self, set: &estimate::Estimate) -> bool {
        use super::choose::{HOLD, KEY, TRY};
        let (s, c) = (set.rows, set.cost);
        let ItemPrice {
            probes: k,
            made_for: w,
            run: r,
        } = self;
        if [s, c, k, w, r].iter().any(|n| n.is_nan()) {
            return true;
        }
        let l = s.max(1.0).log2();
        ITEM_SET_MAKING * c + KEY * s * l + HOLD * s + k * (KEY * l + TRY) <= w * r
    }
}

/// The price of the select item's subquery standing at `at` in `block`, before its set is
/// applied (`docs/sql-rule14-items-plan.md`, section 4): `K` as `probes` says and `W`, through
/// the block's numbers, gathered into `ruled` the first time, and `R`, its plan's estimated
/// cost. Taken on the block as it is: once the set is applied, the block holds it as a source
/// `ruled` has no length for until it is kept. `None` for a block not estimated, which is not
/// priced and reads no length (the review's). Not inlined: it sits under every level of
/// subqueries.
#[inline(never)]
fn item_priced<C: Connector>(
    cx: &Cx<'_, C>,
    block: &Block,
    at: &Standing,
    probes: Probes,
    ruled: &mut Option<Numbers>,
) -> Result<Option<ItemPrice>, Error> {
    if !cx.choices.estimates() {
        return Ok(None);
    }
    if ruled.is_none() {
        *ruled = Some(numbers::gather(cx, &block.sources)?);
    }
    let numbers = ruled.as_ref().expect("gathered above");
    let (kept, made_for) = item_rows(block, numbers, cx.tx.db().collations());
    let probes = match probes {
        Probes::Kept => kept,
        Probes::Read(n) => n,
    };
    let run = estimate::of(&subquery_at(block, at).0.node).cost;
    Ok(Some(ItemPrice {
        probes,
        made_for,
        run,
    }))
}

/// The index of a subquery's plan, `node`, whose read is made from a captured value: its
/// made read's, for a block of one table.
fn correlating_index(node: &Node) -> Option<&str> {
    match node {
        Node::Query {
            access: Access::Made { index, .. },
            ..
        } => Some(index),
        _ => None,
    }
}

/// Section 8 (a) of the heuristics plan: whether the set of `made`, an aggregate, an `IN`
/// or a `NOT IN` of one table whose plan `node` reads through an index for each run, `n`
/// runs made, costs less than its runs, by the statistics of its table, read here where
/// the choices read statistics: `S * TRY + 2 L / n` (`SET_MAKING`) no more than a run's
/// search of the index's first `k` columns and its rows a value, `R / V`, each by id, no
/// more than the table. The `k` columns each a key whose equality is in the column's
/// collation, as a walk takes it; `V` their values as analysed, `L` the table's live rows,
/// `R` the rows the analysis saw; `S` the set's rows, grouped or made distinct by every key
/// (the review's): `V` times the values of each key not among the `k` columns, and for an
/// `IN` and a `NOT IN` of its item, each by an index that starts with it, its equality in
/// its column's collation; `L` where one has none. Each number of values grown with the
/// table, `L / R` where it grew, and `S` no more than `L`. Not analysed, or of an index the
/// analysis did not see, it takes nothing. `keyed` (gate 1 of `docs/sql-new-reads-plan.md`),
/// the set is held keyed by its keys (section 4 of that plan), and so of an `EXISTS` and a
/// `NOT EXISTS` too: a run's probe `KEY * log2 S` and its matches, `S` over the keys' values,
/// each tried, `TRY`; and the key made once, `KEY * S * log2 S / n`, besides `2 L / n`.
fn indexed_takes<C: Connector>(
    cx: &Cx<'_, C>,
    made: &Made,
    node: &Node,
    n: f64,
    keyed: bool,
) -> Result<bool, Error> {
    let ([Source::Table(table, _)], Some(index)) =
        (made.set.sources.as_slice(), correlating_index(node))
    else {
        return Ok(false);
    };
    if cx.analysed() != super::Analysed::Read {
        return Ok(false);
    }
    let columns = table.columns();
    let position = |name: &String| columns.iter().position(|c| c.name() == name);
    // An equality in the column's collation, which an index's walk answers.
    let in_its_collation = |p: usize, by: &Option<String>| columns[p].collation() == by.as_deref();
    let Some(ix) = table.indexes().find(|ix| ix.name() == index) else {
        return Ok(false);
    };
    let k = (ix.columns().iter())
        .take_while(|c| {
            position(c).is_some_and(|p| {
                (made.keys.iter()).any(|(q, by)| *q == p && in_its_collation(p, by))
            })
        })
        .count();
    if k == 0 {
        return Ok(false);
    }
    let first: Vec<Option<usize>> = ix.columns()[..k].iter().map(position).collect();
    let numbers = numbers::gather(cx, &made.set.sources)?;
    let Some(statistics) = &numbers.statistics[0] else {
        return Ok(false);
    };
    let (rows, length) = (statistics.rows() as f64, numbers.lengths[0] as f64);
    let values = |index: &str, k: usize| {
        (statistics.values(index))
            .and_then(|v| v.get(k - 1))
            .map(|&v| v as f64)
            .filter(|&v| v > 0.0)
    };
    let Some(v) = values(index, k).filter(|_| rows > 0.0) else {
        return Ok(false);
    };
    let grown = (length / rows).max(1.0);
    // A column's own values, by an index that starts with it, its equality in its collation.
    let own = |p: usize, by: &Option<String>| {
        let values = (table.indexes())
            .filter(|ix| ix.columns().first().and_then(position) == Some(p))
            .find_map(|ix| values(ix.name(), 1));
        values
            .filter(|_| in_its_collation(p, by))
            .map(|v| v * grown)
    };
    let factors: Vec<Option<f64>> = (made.keys.iter())
        .filter(|(p, by)| !(first.contains(&Some(*p)) && in_its_collation(*p, by)))
        .map(|(p, by)| own(*p, by))
        .collect();
    let keys = (factors.into_iter()).try_fold(v * grown, |set, values| Some(set * values?));
    let set = match made.form {
        Form::In | Form::NotIn => keys.zip(made.item_key.as_ref().and_then(|(p, by)| own(*p, by))),
        _ => keys.map(|keys| (keys, 1.0)),
    }
    .map_or(length, |(keys, item)| (keys * item).min(length));
    let collations = cx.tx.db().collations();
    let guess = Guess::new(
        &made.set.sources,
        &made.set.starts,
        &numbers.lengths,
        &numbers.statistics,
        collations,
        numbers.tuning,
    );
    let by_id = super::choose::by_id(numbers.tuning, length);
    let mut run = guess.search(0, index, k) + (rows / v * by_id).min(length);
    let made_once = SET_MAKING * length / n;
    if keyed {
        // An `EXISTS`'s and a `NOT EXISTS`'s run stops at the first row it finds: of the rows
        // of a value, as many as it reads to find one, the rows its plan's estimate finds a
        // run, at least one (gate 1's check at 1,000 rows a value, where the set lost).
        if matches!(made.form, Form::Exists | Form::NotExists) {
            let finds = estimate::of(node).rows;
            let finds = if finds.is_nan() { 1.0 } else { finds.max(1.0) };
            let read = (rows / v / finds).max(1.0);
            run = guess.search(0, index, k) + (read * by_id).min(length);
        }
        use super::choose::{KEY, TRY};
        let log = set.max(1.0).log2();
        let matched = set / keys.map_or(set, |keys| keys.min(set)).max(1.0);
        return Ok(KEY * log + TRY * matched + made_once + KEY * set * log / n <= run);
    }
    Ok(set * super::choose::TRY + made_once <= run)
}

/// Section 8 (b) of the heuristics plan: whether the outer columns of `made`, an `EXISTS`
/// or a `NOT EXISTS` of `block`, are columns of one table with at least [`MANY_VALUES`]
/// values, as analysed, by the statistics of an index of that table whose first columns
/// are they, each once, in its equality's collation, the values no more than `n`, the rows
/// reaching the conjunct. The block's sources' `numbers` given.
fn many_values(block: &Block, made: &Made, numbers: &Numbers, n: f64) -> bool {
    let mut outer = Vec::new();
    for e in &made.equalities {
        let Bound::Column(p) = e.outer else {
            return false;
        };
        outer.push((p, collation_of(&e.by)));
    }
    let Some(&(first, _)) = outer.first() else {
        return false;
    };
    let Some(s) = (0..block.sources.len())
        .rev()
        .find(|&s| block.starts[s] <= first)
    else {
        return false;
    };
    let (Source::Table(table, _), Some(statistics)) = (&block.sources[s], &numbers.statistics[s])
    else {
        return false;
    };
    let columns = table.columns();
    let start = block.starts[s];
    let mut wanted = Vec::new();
    for (p, collation) in &outer {
        let Some(column) = p.checked_sub(start).and_then(|c| columns.get(c)) else {
            return false;
        };
        if column.collation() != collation.as_deref() {
            return false;
        }
        // Two equalities on one outer column are one column of the index (the review's).
        if !wanted.contains(&column.name()) {
            wanted.push(column.name());
        }
    }
    let m = wanted.len();
    (table.indexes()).any(|ix| {
        let first = ix.columns().get(..m);
        first.is_some_and(|first| wanted.iter().all(|w| first.iter().any(|c| c == w)))
            && (statistics.values(ix.name()))
                .and_then(|v| v.get(m - 1))
                .is_some_and(|&v| (v as f64).min(n) >= MANY_VALUES)
    })
}
/// The bound on a set's estimated bytes (section 8, assumption 13): `HOLD_BYTES`, or what a
/// test sets for this thread.
fn held_bytes() -> f64 {
    #[cfg(test)]
    if let Some(bytes) = HELD_BYTES.get() {
        return bytes as f64;
    }
    crate::sql::exec::HOLD_BYTES as f64
}

#[cfg(test)]
thread_local! {
    /// A bound on a set's bytes in place of `HOLD_BYTES`, for the tests on this thread.
    pub(in crate::sql) static HELD_BYTES: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    /// Whether each block a candidate is undone in is compared whole with what it was, on
    /// this thread.
    pub(in crate::sql) static CHECK_UNDO: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Each candidate weighed on this thread (section 10): the block's cost as it is and
    /// with the set.
    pub(in crate::sql) static WEIGHED: std::cell::RefCell<Vec<(f64, f64)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// How the rule is asked of a block's candidates (`docs/sql-ordered-reads-plan.md`, section
/// 13).
#[derive(Debug, Clone, Copy, PartialEq)]
enum Asked {
    /// As any block's: with the runs made for each row that reaches it.
    Runs,
    /// A block that may read in its keys' order, with the heuristic: every case asked with
    /// the rows that read may read (a select item's subquery: the window's rows, gate 2).
    InOrder(f64),
    /// Such a block without the heuristic: the rule's first case alone, the set made where
    /// no index answers the correlation, and no case weighed by statistics.
    FirstCase,
}

impl Asked {
    /// Whether the block may read in its keys' order: its conjuncts' subqueries made joins
    /// every one, or none.
    fn in_order(self) -> bool {
        self != Asked::Runs
    }
}

/// Whether the rule (section 9, and the heuristics plan's section 8) keeps the candidate
/// `made`, standing at `at` in `block`, whose rows' facts are `facts` and whose plan
/// `answers` its correlation through an index: [`rule_takes`], and where it says to weigh by
/// statistics, [`indexed_takes`] or [`many_values`] with the runs made for it, the block's
/// numbers gathered into `ruled` the first time. As `asked` says
/// (`docs/sql-ordered-reads-plan.md`, section 13): where the block may read in its keys'
/// order, with the rows that read may read, every case asked with them, one the rule keeps
/// outright where they are at least `SET_MAKING`, or for an `EXISTS` `SET_MAKING` times the
/// rows a run is estimated to find, at least one; without the heuristic, the rule's first
/// case alone.
#[allow(clippy::too_many_arguments)]
fn takes_with<C: Connector>(
    cx: &Cx<'_, C>,
    block: &Block,
    made: &Made,
    at: &Standing,
    (facts, answers): (&known::Row, bool),
    asked: Asked,
    ruled: &mut Option<Numbers>,
) -> Result<bool, Error> {
    let collations = cx.tx.db().collations();
    let new_reads = cx.choices.new_reads();
    let says = rule_takes(
        block,
        made,
        facts,
        answers,
        new_reads.rule_keyed && new_reads.keyed,
    );
    match says {
        Says::Yes => Ok(match asked {
            Asked::Runs | Asked::FirstCase => true,
            Asked::InOrder(n) => {
                // An `EXISTS`'s run stops at its first row, so the set is weighed against
                // `finds` of them; a row a `NOT EXISTS` keeps walks every row its run reads
                // (gate 1 of `docs/sql-new-reads-plan.md`, the user's decision).
                let finds = match made.form {
                    Form::Exists => {
                        let rows = estimate::of(&subquery_at(block, at).0.node).rows;
                        if rows.is_nan() { 1.0 } else { rows.max(1.0) }
                    }
                    _ => 1.0,
                };
                n >= SET_MAKING * finds
            }
        }),
        Says::No => Ok(false),
        // The heuristics plan's section 8: weighed by statistics, the block's numbers
        // gathered only here.
        _ if !cx.choices.tuned().subjoins || asked == Asked::FirstCase => Ok(false),
        Says::Indexed | Says::NoKey | Says::Keyed { .. } => {
            if ruled.is_none() {
                *ruled = Some(numbers::gather(cx, &block.sources)?);
            }
            let numbers = ruled.as_ref().expect("gathered above");
            let n = match asked {
                Asked::InOrder(n) => n,
                _ => runs_for(block, at, (numbers, collations), cx.choices.filter_order()),
            };
            let node = &subquery_at(block, at).0.node;
            match says {
                Says::Indexed => indexed_takes(cx, made, node, n, false),
                Says::Keyed { many } => Ok((!many || many_values(block, made, numbers, n))
                    && indexed_takes(cx, made, node, n, true)?),
                _ => Ok(many_values(block, made, numbers, n)),
            }
        }
    }
}

/// Whether every conjunct of `block` that holds a subquery is a candidate `marks` names,
/// that the rule, as `asked`, keeps where the choices weigh by it
/// (`docs/sql-ordered-reads-plan.md`, section 13, the test before any set is applied): a
/// block that may read in its keys' order is made a join only where no conjunct of it would
/// be left holding a subquery. Each candidate made of a copy of its mark's copy, measured
/// when it was made.
#[allow(clippy::too_many_arguments)]
fn every_conjunct<C: Connector>(
    cx: &Cx<'_, C>,
    block: &Block,
    marks: &[Mark],
    copies: &[(usize, Box<Block>, bool)],
    asked: Asked,
    facts: &mut Option<known::Row>,
    ruled: &mut Option<Numbers>,
) -> Result<bool, Error> {
    for (i, c) in block.conjuncts.iter().enumerate() {
        if !c.bound.holds_subquery() {
            continue;
        }
        let mark = marks
            .iter()
            .copied()
            .find(|m| matches!(standing(block, m.id), Some(Standing::Conjunct(j)) if j == i));
        let Some(mark) = mark else {
            return Ok(false);
        };
        let Some((_, copy, answers)) = copies.iter().find(|(id, ..)| *id == mark.id) else {
            return Ok(false);
        };
        let at = Standing::Conjunct(i);
        let Some(made) = candidate(block, mark, &at, copy.clone()) else {
            return Ok(false);
        };
        if cx.choices.weighed() == Weigh::Rule {
            let facts = facts.get_or_insert_with(|| known::row(block));
            if !takes_with(cx, block, &made, &at, (facts, *answers), asked, ruled)? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// `block` put back as it was before every set of `applied`, the last undone first.
fn undo_every(block: &mut Block, applied: &mut Vec<Applied>) {
    while let Some(applied) = applied.pop() {
        undo(block, applied);
    }
}

/// What `block` costs as the estimate sees it (section 10), its sources' `numbers` given:
/// the estimate `join::read` makes of a block by the same functions, over the block by
/// reference, before stage 1's rewrite and with no pick (each table's read by the rule): a
/// `Problem` of its sources, its loops ordered and costed, then its tail
/// (`estimate::block`), then one run of each uncorrelated subquery it holds and of each
/// subquery in its `FROM`, counted in the one run weighed (assumption 12). A conjunct that
/// runs a correlated subquery costs a run for each row that reaches it, and an item's a
/// run for each row that reaches the tail. A block of one source is a `Problem` of one.
pub(in crate::sql) fn cost(block: &Block, numbers: &Numbers, collations: &Collations) -> f64 {
    let layout = Layout::of(&block.joined);
    let problem = Problem::new(
        &block.sources,
        &block.starts,
        &layout,
        &block.conjuncts,
        numbers,
        collations,
        vec![None; block.sources.len()],
    );
    let loops = problem.order();
    let costing = problem.costed_as(&loops, None);
    let tail = estimate::Tail {
        group: block.group.as_ref(),
        distinct: block.distinct.is_some(),
        output: &block.output,
        order: &block.order,
        window: block.window,
    };
    let r = width(block);
    let values = |p| (p < r).then(|| problem.guess().values(p));
    let estimate = estimate::block(costing.rows, costing.cost, costing.whole, tail, values);
    let mut roots = roots(block).into_iter();
    estimate.cost
        + estimate::subquery_costs(&mut roots, false)
        + estimate::derived_costs(&block.sources)
}

/// Whether the weighing keeps a set (section 10): where the block costs less with it than
/// `before`, a tie not.
pub(in crate::sql) fn keeps(before: f64, after: f64) -> bool {
    after < before
}

/// The marked subqueries of `block` decided, after its `finish` (section 3): for each mark,
/// in the order its form stands, with a copy: whether it is a candidate (section 4), then
/// whether it is kept, by the choices' [`Choices::weighed`] (`Always` every candidate,
/// `Rule` section 9's rule, `Chosen` the estimate's weighing of section 10, where the
/// choices estimate); then the set applied, carried into as stage 4 carries into a
/// subquery in `FROM` (`from::carry`), and read (`block::read_derived`), undone where its
/// estimate passes what a held table may hold, or, weighed, where the block with it costs
/// no less than the block without it (a tie too), whose cost the next candidate is then
/// weighed against. Each rule kept notes itself.
///
/// A block rule 14 is of, the rule lifted (`docs/sql-ordered-reads-plan.md`, section 13):
/// where it sorts whatever is done ([`runs_in_order`] `None`), as any block; where an index
/// holds its keys, with `InOrder::runs_expected`, every case of the rule asked with the rows
/// the read in order may read, without it the rule's first case alone ([`Asked`]), and
/// either way only where every conjunct holding a subquery is a candidate it keeps
/// ([`every_conjunct`]); one of its conjuncts' sets not made after all, or undone, every set
/// made before it undone too, the last first, and nothing more made. A select item's subquery
/// of such a block is asked with the window's rows, and with `InOrder::items_sorted` and the
/// set keyed priced ([`item_priced`], `docs/sql-rule14-items-plan.md`), where the block sorts
/// whatever is done too, but a grouping or an `ordered` one. Not inlined: it sits under every
/// level of subqueries.
#[inline(never)]
pub(super) fn decided<C: Connector>(
    cx: &Cx<'_, C>,
    block: &mut Block,
    marked: Marked,
    done: &mut Done,
) -> Result<(), Error> {
    let Marked {
        mut marks,
        mut copies,
    } = marked;
    let weigh = cx.choices.weighed();
    let chosen = weigh == Weigh::Chosen && cx.choices.estimates();
    let collations = cx.tx.db().collations();
    // The block as it is, its numbers and its cost, once a candidate is weighed.
    let mut weighed: Option<(Numbers, f64)> = None;
    // What is known of the block's rows as `finish` left it, once the rule asks.
    let mut facts: Option<known::Row> = None;
    // The block's numbers, once the rule widened by statistics asks
    // (`docs/sql-heuristics-plan.md`, section 8), a set kept given its rows.
    let mut ruled: Option<Numbers> = None;
    // Rule 14 lifted (`docs/sql-ordered-reads-plan.md`, section 13): the rows a read in the
    // keys' order may read, where an index holds them.
    let fourteen = rule_14(block);
    let asked = match fourteen {
        false => Asked::Runs,
        true => match runs_in_order(cx, block)? {
            None => Asked::Runs,
            Some(n) if cx.choices.in_order().runs_expected => Asked::InOrder(n),
            Some(_) => Asked::FirstCase,
        },
    };
    // A select item's subquery of such a block, made for the window's rows alone, asked with
    // them (gate 2, 1 December 2026). Where the block sorts whatever is done, gate 2 never made
    // it a join (part seven B: 787 times the runs, its set tried row by row before the sort);
    // since the set is keyed, with `InOrder::items_sorted`, it is asked so there too, but in a
    // grouping or an `ordered` block, and priced with a probe for every row the block keeps
    // (`docs/sql-rule14-items-plan.md`, sections 3 and 4); within the budget, with the switch,
    // priced too, with a probe for every row the read in order may read (its gate 1's
    // criterion 4). The switch stands only where the set is keyed (`NewReads::keyed`): the price
    // is a keyed set's, and an unkeyed set is tried row by row, as gate 2 found (the review's).
    // A `SELECT DISTINCT` makes its items for every row it reads, so its are asked as any
    // block's; without the heuristic, the rule's first case alone, as the conjuncts.
    let items_sorted = cx.choices.in_order().items_sorted && cx.choices.new_reads().keyed;
    let count = block.window.map_or(0.0, |w| w.count as f64);
    let (item_asked, priced) = match (fourteen, asked) {
        (false, _) | (true, Asked::FirstCase) => (Some(asked), None),
        (true, Asked::Runs) if block.distinct.is_some() => (Some(asked), None),
        (true, Asked::Runs) if items_sorted && block.group.is_none() && !block.ordered => {
            (Some(Asked::InOrder(count)), Some(Probes::Kept))
        }
        (true, Asked::Runs) => (None, None),
        (true, Asked::InOrder(n)) => (
            Some(Asked::InOrder(count)),
            items_sorted.then_some(Probes::Read(n)),
        ),
    };
    if asked.in_order()
        && !every_conjunct(cx, block, &marks, &copies, asked, &mut facts, &mut ruled)?
    {
        return Ok(());
    }
    // Such a block's conjuncts first (an item is a scalar): their sets are then the last
    // applied when they are undone together (`undo` pops the last source), and no item is
    // made a join before they are undone, after which none is (section 13: no join is left
    // with a conjunct holding a subquery; an item is weighed only once every conjunct's
    // set stands).
    if asked.in_order() {
        marks.sort_by_key(|mark| mark.form == Form::Scalar);
    }
    // The conjuncts' sets applied to such a block, to undo together, and what was noted and
    // the block as they were before the first.
    let mut applied_all: Vec<Applied> = Vec::new();
    #[cfg(test)]
    let first_noted = note::rules_now();
    #[cfg(test)]
    let first_before = (asked.in_order() && CHECK_UNDO.get()).then(|| block.clone());
    for mark in marks {
        let Some(place) = copies.iter().position(|(id, ..)| *id == mark.id) else {
            continue;
        };
        let (_, copy, answers) = copies.swap_remove(place);
        let Some(at) = standing(block, mark.id) else {
            continue;
        };
        // A conjunct of a block that may read in order: every one made, or none.
        let all = asked.in_order() && matches!(at, Standing::Conjunct(_));
        let kept = match weigh {
            Weigh::Always | Weigh::Rule => true,
            Weigh::Chosen => chosen,
            Weigh::Never => false,
        };
        if !kept {
            continue;
        }
        let Some(made) = candidate(block, mark, &at, copy) else {
            if all {
                undo_every(block, &mut applied_all);
                #[cfg(test)]
                note::put_back(first_noted);
                break;
            }
            continue;
        };
        if weigh == Weigh::Rule {
            let asked = match at {
                Standing::Item(..) => item_asked,
                Standing::Conjunct(_) => Some(asked),
            };
            let Some(asked) = asked else {
                continue;
            };
            let facts = facts.get_or_insert_with(|| known::row(block));
            let row = (&*facts, answers);
            if !takes_with(cx, block, &made, &at, row, asked, &mut ruled)? {
                if all {
                    undo_every(block, &mut applied_all);
                    #[cfg(test)]
                    note::put_back(first_noted);
                    break;
                }
                continue;
            }
        }
        if chosen && weighed.is_none() {
            let numbers = numbers::gather(cx, &block.sources)?;
            let before = cost(block, &numbers, collations);
            weighed = Some((numbers, before));
        }
        // A select item's set of rule 14's block priced: its numbers taken before the set is
        // applied (`docs/sql-rule14-items-plan.md`, section 4).
        let price = match (&at, priced) {
            (Standing::Item(..), Some(probes)) if weigh == Weigh::Rule => {
                item_priced(cx, block, &at, probes, &mut ruled)?
            }
            _ => None,
        };
        #[cfg(test)]
        let before = CHECK_UNDO.get().then(|| block.clone());
        // The rules noted so far, put back where the set is undone: what was carried into it
        // and what its read fired are not in the plan (the review's).
        #[cfg(test)]
        let noted = note::rules_now();
        let form = made.form;
        let applied = apply(block, made, at);
        let set_at = applied.n;
        from::carry(collations, block, applied.n);
        let Some(Source::Derived(derived)) = block.sources.get_mut(applied.n) else {
            unreachable!("the set pushed");
        };
        let blocks = derived.bound.take().expect("a set is bound");
        let node = block::read_derived(cx, blocks, done)?;
        let set = estimate::of(&node);
        let rows = set.rows;
        derived.node = node;
        // A set held in memory outside the budget is not made past it (assumption 13):
        // with no estimate (none is made under an order and reads a test gives with no
        // lengths) it is made.
        let past = !rows.is_nan() && rows * ROW_BYTES as f64 > held_bytes();
        // A select item's set its price refuses, undone as one past the bound: the last set
        // applied, never among a conjunct's.
        let refused = !past && price.is_some_and(|price| !price.keeps(&set));
        // Weighed: kept where the block costs less with it.
        let mut with = None;
        if chosen && !past {
            let (numbers, before) = weighed.as_ref().expect("weighed");
            let mut numbers = numbers.clone();
            numbers.lengths.push(rows.ceil() as u64);
            numbers.statistics.push(None);
            let after = cost(block, &numbers, collations);
            #[cfg(test)]
            WEIGHED.with(|w| w.borrow_mut().push((*before, after)));
            if keeps(*before, after) {
                with = Some((numbers, after));
            }
        }
        if past || refused || (chosen && with.is_none()) {
            undo(block, applied);
            #[cfg(test)]
            note::put_back(noted);
            #[cfg(test)]
            if let Some(before) = before {
                assert_eq!(*block, before, "a candidate undone puts its block back");
            }
            // A conjunct's set undone: every set made before it too, and nothing more.
            if all {
                undo_every(block, &mut applied_all);
                #[cfg(test)]
                note::put_back(first_noted);
                #[cfg(test)]
                if let Some(first) = &first_before {
                    assert_eq!(block, first, "every set undone puts the block back");
                }
                break;
            }
            continue;
        }
        if with.is_some() {
            weighed = with;
        }
        if let Some(numbers) = &mut ruled {
            numbers.lengths.insert(set_at, rows.ceil() as u64);
            numbers.statistics.insert(set_at, None);
        }
        note::fired(match form {
            Form::Exists | Form::In => Rule::SubSet,
            Form::NotExists | Form::NotIn => Rule::SubAnti,
            Form::Scalar => Rule::SubGrouped,
        });
        if all {
            applied_all.push(applied);
        }
    }
    Ok(())
}
