//! A subquery in `FROM` merged into the block around it, or carried into
//! (`docs/sql-from-merge-plan.md`): a step of the pass, after the proofs. Today's
//! alternative, a subquery made once into memory and scanned, stays for what is not merged.
//!
//! - **The step** ([`step`], section 3): for each subquery in `FROM` of a block, in the
//!   order written, its holder by the rule `finish` reads it by (`block::holder_in_from`),
//!   what that holder does not read left out of it (`proofs::unread`), then the merge
//!   where section 5 lets it, else what section 9 carries in. It merges one at a time, and
//!   says so: the pass runs the proofs again on the block as it then is, and the step
//!   again. Nothing recurses: a subquery in `FROM` of a merged one is a source of the block
//!   from then on, and the next round looks at it.
//! - **Which is merged** ([`mergeable`], section 5): one plain block (no grouping, no
//!   `DISTINCT`, no `LIMIT`, no compound), its sort keys gone already or the block's to
//!   take, no `RIGHT JOIN` in it and one table across an outer join, every item named
//!   past a fill a bare column, every item named holding no subquery, within the budget,
//!   and no conjunct that reads nothing and is no constant; in a block that runs once a
//!   statement, under no order and no lengths a test gave.
//! - **The merge** ([`merge`], sections 6 to 8): its tables take its place among the
//!   sources, its conjuncts stand at the head of the block's list, each column of it the
//!   block names becomes its item (`Bound::placed`, a constant put in folded), and a
//!   conjunct of the block that can fail waits for its tables where it could be placed
//!   before its own conjuncts are evaluated. That rests on the executor taking a filter's
//!   conjuncts in turn and stopping at the first that is not TRUE (`exec::keeps`): the
//!   subquery's, at the head of the list, are TRUE of a row before the block's see it.
//! - **What is carried in** ([`carry`], section 9): a copy of each condition on its
//!   columns alone that cannot fail, written or inferred through an equality, put in its
//!   `WHERE`, its `HAVING` or each arm of its compound; the original stays.
//! - **The mark** ([`mark`], section 3): a block whose order reaches a value, of one
//!   table with no sort key, reads in row id order.
//!
//! Every rule is a loop over lists of its own, and a function of its own, not inlined:
//! the step sits under every level of subqueries (section 14).

use super::block::{self, Block, Blocks};
use super::conditions::{self, Kind};
use super::join::{self, Conjunct, Joined, Layout};
use super::proofs::{self, Holder};
use super::{Choices, Derived, LoopOrder, Source, index};
use crate::model::tables::{Collations, Column, Type};
use crate::sql::exec::note::{self, Rule};
use crate::sql::expr::{Bound, By, CompareOp, Placed};
use crate::sql::names;

/// The nodes a merge copies, at most, over every naming of an item that is neither a bare
/// column nor a constant (section 4): not measured (assumption 9).
pub(in crate::sql) const MERGE_NODES: usize = 1_024;

/// The height of a tree a merge leaves, at most: the height the parser lets an expression
/// be written (section 4).
pub(in crate::sql) const MERGE_HEIGHT: usize = 128;

/// The width of `block`'s row: its sources' columns side by side.
fn width(block: &Block) -> usize {
    match (block.starts.last(), block.sources.last()) {
        (Some(start), Some(source)) => start + source.width(),
        _ => 0,
    }
}

/// The places of the groups of `layout` the source at `w` is a member of: its groups.
fn groups_of(layout: &Layout, w: usize) -> Vec<usize> {
    (0..layout.groups.len())
        .filter(|&g| layout.groups[g].members.contains(&w))
        .collect()
}

/// The step (section 3), over `block`, an `arm` of a compound or not, which runs `once` a
/// statement or for each row: each subquery in its `FROM`, in the order written, left
/// without what its holder does not read where the proofs are on; then, where the merges
/// are, merged or carried into. Whether it merged one: it merges one at a time. Not
/// inlined, and a loop over the block's sources: it sits under every level of subqueries.
#[inline(never)]
pub(in crate::sql) fn step(
    choices: &Choices,
    collations: &Collations,
    block: &mut Block,
    arm: bool,
    once: bool,
) -> bool {
    if !choices.proofs() {
        return false;
    }
    let holder = block::holder_in_from(block);
    // A test's order and lengths name the sources as written (assumption 19).
    let given = matches!(choices.order, LoopOrder::Given(_)) || choices.lengths.is_some();
    for w in 0..block.sources.len() {
        let Source::Derived(derived) = &mut block.sources[w] else {
            continue;
        };
        // One read already, a set a subquery was made (`docs/sql-subquery-joins-plan.md`,
        // section 12), is neither merged nor carried into.
        let Some(blocks) = derived.bound.as_mut() else {
            continue;
        };
        proofs::unread(blocks, holder);
        if !choices.merges() {
            continue;
        }
        // A block that runs for each row merges one where an index then answers an
        // equality to a captured value (`docs/sql-heuristics-plan.md`, section 9).
        let run = !once && choices.tuned().runs;
        if !given
            && (once || run)
            && mergeable(block, w, holder, arm)
            && (once || answered_in_runs(collations, block, w))
        {
            let k = match &block.sources[w] {
                Source::Derived(derived) => match &derived.bound {
                    Some(Blocks::One(s)) => s.sources.len(),
                    _ => 0,
                },
                _ => 0,
            };
            let marked = !once || !block.merged_runs.is_empty();
            merge(collations, block, w);
            // Its tables marked where a merge into a block run for each row brought them,
            // the marks of the others kept in step.
            if marked {
                let mut runs = std::mem::take(&mut block.merged_runs);
                runs.resize(block.sources.len() + 1 - k, false);
                runs.splice(w..w + 1, std::iter::repeat_n(!once, k));
                block.merged_runs = runs;
            }
            note::fired(match once {
                true => Rule::FromMerged,
                false => Rule::FromMergedRun,
            });
            return true;
        }
        carry(collations, block, w);
    }
    false
}

/// The mark (section 3, assumption 23), once the pass's loop ends, where the merges are
/// on: a block `ordered` of one source, no grouping, no `DISTINCT` and no sort key reads
/// in row id order, the order a scan gives and the reference has, whether a merge left it
/// so or it was written so.
pub(super) fn mark(choices: &Choices, block: &mut Block) {
    if choices.merges()
        && block.ordered
        && block.sources.len() == 1
        && block.group.is_none()
        && block.distinct.is_none()
        && block.order.is_empty()
    {
        block.by_row_id = true;
    }
}

// Which subquery is merged (section 5).

/// Whether the subquery in `FROM` at `w` of `block`, of `holder`, is merged (section 5's
/// rules 3 to 11; the step asks 1 and 2): one block, plain; its sort keys gone, or its
/// holder `Kept` and the block no arm; no `RIGHT JOIN` in it, and one source where it is
/// joined by `LEFT` or `RIGHT JOIN`; no conjunct where it is joined by `RIGHT JOIN` and
/// another `RIGHT JOIN` is written after it; no conjunct that reads no column and is no
/// constant; and the namings of its items within [`names_within`]'s rules.
#[inline(never)]
fn mergeable(block: &Block, w: usize, holder: Holder, arm: bool) -> bool {
    let Source::Derived(derived) = &block.sources[w] else {
        return false;
    };
    let Some(Blocks::One(s)) = &derived.bound else {
        return false;
    };
    if s.group.is_some() || s.distinct.is_some() || s.window.is_some() {
        return false;
    }
    if !s.order.is_empty() && (holder != Holder::Kept || arm) {
        return false;
    }
    let joined = block.joined[w];
    if s.joined.contains(&Joined::Right)
        || (matches!(joined, Joined::Left | Joined::Right) && s.sources.len() > 1)
    {
        return false;
    }
    if joined == Joined::Right
        && !s.conjuncts.is_empty()
        && block.joined[w + 1..].contains(&Joined::Right)
    {
        return false;
    }
    if (s.conjuncts.iter()).any(|c| !c.bound.is_const() && c.bound.columns().is_empty()) {
        return false;
    }
    names_within(block, w, s)
}

/// Whether every naming by `block` of a column of the subquery at `w`, whose block is `s`,
/// keeps the rules (section 5, rules 8 to 10): each item named where a row of NULLs can be
/// seen a bare column, which is NULL there as the subquery's column was; each item named
/// that is no bare column and no constant holding no subquery; and the copies within the
/// budget, `MERGE_NODES` copied over every naming, no naming at a depth that with its
/// item's height passes `MERGE_HEIGHT`. A row of NULLs is seen where an outer join fills
/// the subquery, anywhere but in a conjunct inside every one of its groups (rule 8); and,
/// found by the review, where the block groups with no `GROUP BY`: over no row its one
/// group shows a row of NULLs, which its items, its `HAVING` and its sort keys read (an
/// aggregate's argument and a conjunct read the rows themselves).
fn names_within(block: &Block, w: usize, s: &Block) -> bool {
    let start = block.starts[w];
    let n = block.sources[w].width();
    let layout = Layout::of(&block.joined);
    let groups = groups_of(&layout, w);
    let filled = !groups.is_empty();
    let one_group = block.group.as_ref().is_some_and(|g| g.keys.is_empty());
    // A conjunct inside every one of its groups sees only rows its tables gave.
    let seen = |c: &Conjunct| {
        let inside = layout.inside(c.on);
        filled && !groups.iter().all(|g| inside.contains(g))
    };
    // Each root, and whether a row of NULLs can be seen there.
    let shown = filled || one_group;
    let mut roots: Vec<(&Bound, bool)> = Vec::new();
    roots.extend(block.output.iter().map(|o| (&o.value, shown)));
    roots.extend(block.conjuncts.iter().map(|c| (&c.bound, seen(c))));
    if let Some(group) = &block.group {
        roots.extend(group.keys.iter().map(|k| (&k.value, filled)));
        roots.extend(
            group
                .aggregates
                .iter()
                .filter_map(|a| a.arg.as_ref().map(|b| (b, filled))),
        );
        roots.extend(group.having.as_ref().map(|b| (b, shown)));
    }
    roots.extend(block.order.iter().map(|k| (&k.value, shown)));
    // Each item's nodes, height and whether it holds a subquery, measured once.
    let mut measures: Vec<Option<(usize, usize, bool)>> = vec![None; n];
    let mut copied = 0;
    let mut named = Vec::new();
    for (root, nulls) in roots {
        named.clear();
        root.named(&mut named);
        for &(p, depth) in &named {
            let Some(c) = p.checked_sub(start).filter(|&c| c < n) else {
                continue;
            };
            let item = &s.output[c].value;
            match item {
                Bound::Column(_) => continue,
                _ if nulls => return false,
                Bound::Const(_) => continue,
                _ => {}
            }
            let (nodes, height, holds) = *measures[c]
                .get_or_insert_with(|| (item.nodes(), item.height(), item.holds_subquery()));
            copied += nodes;
            if holds || copied > MERGE_NODES || depth + height > MERGE_HEIGHT {
                return false;
            }
        }
    }
    true
}

/// Whether the subquery in `FROM` at `w` of `block`, a block that runs for each row, is
/// merged into it (`docs/sql-heuristics-plan.md`, section 9): where, merged, the read of
/// one of its tables takes an index for a captured value, by the rule a made read is picked
/// by (`index::made_looked`, which reads nothing) over that table's conjuncts of the
/// block's scope, the subquery's own and the block's that read it alone with its items put
/// in, an equality to a captured value among what the index's walk takes; none of the
/// subquery's own conjuncts can fail, nor would a conjunct of the block once its items are
/// put in; and the merged block within `MERGE_NODES` as `sub::copy_of` measures it, every
/// root of the block with the items it names put in, and the subquery's conjuncts (the
/// review's). Its section 5 rules are `mergeable`'s, asked apart.
fn answered_in_runs(collations: &Collations, block: &Block, w: usize) -> bool {
    let Source::Derived(derived) = &block.sources[w] else {
        return false;
    };
    let Some(Blocks::One(s)) = &derived.bound else {
        return false;
    };
    if (s.conjuncts.iter()).any(|c| c.bound.fails()) {
        return false;
    }
    let (start, n) = (block.starts[w], block.sources[w].width());
    let item = |p: usize| (p.checked_sub(start).filter(|&c| c < n)).map(|c| &s.output[c].value);
    let mut nodes: usize = s.conjuncts.iter().map(|c| c.bound.nodes()).sum();
    let mut named = Vec::new();
    for root in super::sub::roots(block) {
        nodes += root.nodes();
        named.clear();
        root.named(&mut named);
        for &(p, _) in &named {
            nodes += item(p).map_or(0, |value| value.nodes() - 1);
        }
        if nodes > MERGE_NODES {
            return false;
        }
    }
    for c in &block.conjuncts {
        named.clear();
        c.bound.named(&mut named);
        if (named.iter()).any(|&(p, _)| item(p).is_some_and(Bound::fails)) {
            return false;
        }
    }
    let layout = Layout::of(&block.joined);
    // The block's conjuncts of its scope that read the subquery alone, its items put in:
    // over the subquery's row.
    let place = |p: usize| match p.checked_sub(start).filter(|&c| c < n) {
        Some(c) => match &s.output[c].value {
            Bound::Column(q) => Placed::Column(*q),
            value => Placed::Value(value),
        },
        None => Placed::Column(p),
    };
    let mut placed = Vec::new();
    for c in &block.conjuncts {
        if c.reads.as_slice() != [w] || !layout.inside(c.on).is_empty() {
            continue;
        }
        let mut bound = c.bound.clone();
        if bound.placed(&place) {
            bound.folded(collations);
        }
        placed.push(bound);
    }
    if placed.is_empty() {
        return false;
    }
    let s_layout = Layout::of(&s.joined);
    for (j, source) in s.sources.iter().enumerate() {
        let Source::Table(table, _) = source else {
            continue;
        };
        let (from, width) = (s.starts[j], source.width());
        let alone = |b: &Bound| {
            let columns = b.columns();
            !columns.is_empty() && columns.iter().all(|&p| p >= from && p < from + width)
        };
        let list: Vec<&Bound> = (s.conjuncts.iter())
            .filter(|c| s_layout.inside(c.on).is_empty())
            .map(|c| &c.bound)
            .chain(placed.iter())
            .filter(|b| alone(b))
            .collect();
        let Some(looked) = index::made_looked(table, from, collations, &list) else {
            continue;
        };
        let captured = (looked.templates.iter()).any(|t| {
            matches!(
                &t.form,
                index::Form::Value {
                    op: CompareOp::Eq,
                    value: index::Operand::Captured(_),
                    ..
                }
            )
        });
        if captured {
            return true;
        }
    }
    false
}

// What a merge does (sections 6 to 8).

/// `block` with its subquery in `FROM` at `w` merged (section 6): its sources in its
/// place, the first joined as it was; its expressions moved to the block's row; the
/// block's expressions given its items where they name its columns, a constant put in
/// folded, and the positions after its columns moved by the difference of the widths;
/// its conjuncts at the head of the list, a `WHERE`'s given the `on` section 7 says; the
/// places a conjunct of the block is of and waits for moved; section 8's `waits`; its sort
/// keys the block's, where it has some left; and the names its sources go by.
#[inline(never)]
fn merge(collations: &Collations, block: &mut Block, w: usize) {
    let n = block.sources[w].width();
    let Source::Derived(derived) = block.sources.remove(w) else {
        unreachable!("a subquery in FROM");
    };
    let Derived { name, bound, .. } = *derived;
    let Some(Blocks::One(s)) = bound else {
        unreachable!("a plain block");
    };
    let m = width(&s);
    let Block {
        mut sources,
        joined: mut s_joined,
        mut conjuncts,
        mut output,
        mut order,
        ..
    } = *s;
    let start = block.starts[w];
    let k = sources.len();
    let was = block.joined[w];
    let right_after = block.joined[w + 1..].contains(&Joined::Right);
    // Its expressions, over its own row, moved to the block's.
    let shift = |p: usize| start + p;
    for c in &mut conjuncts {
        c.bound.moved(&shift, None);
    }
    for o in &mut output {
        o.value.moved(&shift, None);
    }
    for key in &mut order {
        key.value.moved(&shift, None);
    }
    // The block's: a column of the subquery its item, a later position moved.
    let read_t: Vec<bool> = block
        .conjuncts
        .iter()
        .map(|c| c.reads.contains(&w))
        .collect();
    let place = |p: usize| {
        if p < start {
            Placed::Column(p)
        } else if p < start + n {
            match &output[p - start].value {
                Bound::Column(q) => Placed::Column(*q),
                value => Placed::Value(value),
            }
        } else {
            Placed::Column(p - n + m)
        }
    };
    let put = |bound: &mut Bound| {
        if bound.placed(&place) {
            bound.folded(collations);
        }
    };
    for o in &mut block.output {
        put(&mut o.value);
    }
    for c in &mut block.conjuncts {
        put(&mut c.bound);
    }
    if let Some(group) = &mut block.group {
        for key in &mut group.keys {
            put(&mut key.value);
        }
        for aggregate in &mut group.aggregates {
            if let Some(arg) = &mut aggregate.arg {
                put(arg);
            }
        }
        if let Some(having) = &mut group.having {
            put(having);
        }
    }
    for key in &mut block.order {
        put(&mut key.value);
    }
    // A sort key a constant item made a constant orders nothing, as the binder drops one
    // written so.
    block.order.retain(|key| !key.value.is_const());
    // The sources: its own in its place, the first joined as it was.
    let others: Vec<String> = block
        .sources
        .iter()
        .map(|s| goes_by(s).to_string())
        .collect();
    named_sources(&mut sources, &name, &others);
    s_joined[0] = was;
    block.sources.splice(w..w, sources);
    block.joined.splice(w..=w, s_joined);
    let mut starts = Vec::with_capacity(block.sources.len());
    let mut at = 0;
    for source in &block.sources {
        starts.push(at);
        at += source.width();
    }
    block.starts = starts;
    // The block's conjuncts: an `ON` after it moved, the places waited for moved, its
    // place every place of its sources.
    let place_of = |v: usize| if v > w { v + k - 1 } else { v };
    for c in &mut block.conjuncts {
        c.on = c.on.map(place_of);
        let mut waits = Vec::with_capacity(c.waits.len());
        for &x in &c.waits {
            if x == w {
                waits.extend(w..w + k);
            } else {
                waits.push(place_of(x));
            }
        }
        waits.sort_unstable();
        waits.dedup();
        c.waits = waits;
    }
    // Its conjuncts (section 7): an `ON`'s at its source's new place; a `WHERE`'s inside
    // exactly the groups the subquery was.
    for c in &mut conjuncts {
        c.on = match c.on {
            Some(j) => Some(w + j),
            None => match was {
                Joined::Left => Some(w),
                Joined::Right => None,
                _ if right_after => Some(w),
                _ => None,
            },
        };
        for x in &mut c.waits {
            *x += w;
        }
    }
    for c in conjuncts.iter_mut().chain(block.conjuncts.iter_mut()) {
        c.reads = conditions::reads_of(&c.bound, &block.starts);
    }
    // Section 8: a conjunct of the block that can fail waits for the subquery's tables
    // where, free, it could be placed before the subquery's own conjuncts are evaluated.
    let layout = Layout::of(&block.joined);
    let groups = groups_of(&layout, w);
    for (c, &read_t) in block.conjuncts.iter_mut().zip(&read_t) {
        if !c.bound.fails() {
            continue;
        }
        let wanted = if k > 1 {
            // One that reads nothing is placed at the first table of the loops, unless an
            // outer join it is inside, and the subquery is not, places it.
            let inside = layout.inside(c.on);
            read_t || (c.reads.is_empty() && inside.iter().all(|g| groups.contains(g)))
        } else {
            read_t && !c.reads.contains(&w)
        };
        if wanted {
            for x in w..w + k {
                if !c.waits.contains(&x) {
                    c.waits.push(x);
                }
            }
        }
    }
    conjuncts.append(&mut block.conjuncts);
    block.conjuncts = conjuncts;
    // Its sort keys, where it kept them: the block's, which read it alone and had none.
    if !order.is_empty() {
        debug_assert!(block.order.is_empty(), "a block with sort keys of its own");
        block.order = order;
    }
}

/// The name `source` goes by in its block: its alias, else its stored name; a subquery's
/// alias.
fn goes_by(source: &Source) -> &str {
    match source {
        Source::Table(table, alias) => alias.alias().unwrap_or(table.name()),
        Source::System(table, alias) => alias.as_deref().unwrap_or(table.name()),
        Source::Derived(derived) => &derived.name,
    }
}

/// `source` to go by `name`.
fn go_by(source: &mut Source, name: &str) {
    match source {
        Source::Table(_, alias) => alias.set_alias(name),
        Source::System(_, alias) => *alias = Some(name.into()),
        Source::Derived(derived) => derived.name = name.to_string(),
    }
}

/// The names a merged subquery's `sources` go by, for the text of an `EXPLAIN` alone
/// (section 6, assumption 21): one source the subquery's alias, `alias`; several each its
/// own, or `<alias>_<its name>` where a source of the block, among `others`, or one named
/// before it goes by that name already, without regard to case, numbered `_2` on past a
/// name taken.
fn named_sources(sources: &mut [Source], alias: &str, others: &[String]) {
    if let [one] = sources {
        go_by(one, alias);
        return;
    }
    let mut taken: Vec<String> = others.to_vec();
    for source in sources {
        let own = goes_by(source).to_string();
        let is_taken =
            |name: &str, taken: &[String]| names::taken(name, taken.iter().map(String::as_str));
        if !is_taken(&own, &taken) {
            taken.push(own);
            continue;
        }
        let base = format!("{alias}_{own}");
        let mut name = base.clone();
        let mut i = 2;
        while is_taken(&name, &taken) {
            name = format!("{base}_{i}");
            i += 1;
        }
        go_by(source, &name);
        taken.push(name);
    }
}

// Conditions carried in (section 9).

/// Where a copy of a condition goes in a subquery's block.
enum Copied {
    /// Among its `WHERE`'s conjuncts.
    Where(Bound),
    /// `AND`ed to its `HAVING`, over the group row.
    Having(Bound),
    /// Nowhere: the block holds one the same already.
    Held,
}

impl Copied {
    /// The nodes it copies.
    fn nodes(&self) -> usize {
        match self {
            Copied::Where(b) | Copied::Having(b) => b.nodes(),
            Copied::Held => 0,
        }
    }
}

/// Conditions carried into the subquery in `FROM` at `w` of `block`, which stays (section
/// 9): each candidate, a conjunct of the block inside exactly its groups that reads it
/// alone and waits for nothing, and each condition the inference copies onto a column of
/// it in that scope (a scope of one group lent the block's conditions, as stage 3 lends
/// them), that holds no subquery and reads no captured value; put, with each item it names
/// in its place, where [`into_block`] says, into its block or into every arm of its
/// compound, within the budget for each. The original stays where it is. Not inlined.
#[inline(never)]
pub(super) fn carry(collations: &Collations, block: &mut Block, w: usize) {
    let Block {
        sources,
        starts,
        joined,
        conjuncts,
        ..
    } = block;
    let layout = Layout::of(joined);
    let groups = groups_of(&layout, w);
    let mut candidates: Vec<Bound> = Vec::new();
    // Measured before it is cloned: a conjunct the binder copied an alias into can be some
    // 250 levels, and a copy taller than `MERGE_HEIGHT` goes nowhere.
    let fits = |b: &Bound| b.height() <= MERGE_HEIGHT && !b.holds_subquery() && !b.reads_outer();
    for c in conjuncts.iter() {
        if layout.inside(c.on) == groups && c.reads == [w] && c.waits.is_empty() && fits(&c.bound) {
            candidates.push(c.bound.clone());
        }
    }
    // Inferred (step 5): in the scope of exactly its groups, as stage 1 infers for it.
    let scopes = conditions::scopes(conjuncts, &layout);
    if let Some((_, members)) = scopes.iter().find(|(set, _)| *set == groups) {
        let lent = match groups.as_slice() {
            &[g] => conditions::lent(conjuncts, &scopes[0].1, &layout, starts, g),
            _ => Vec::new(),
        };
        let scope: Vec<&Bound> = (members.iter().chain(&lent))
            .map(|&i| &conjuncts[i].bound)
            .collect();
        for inferred in conditions::inferred_quietly(&scope).inferred {
            if matches!(inferred.kind, Kind::Copy { .. })
                && conditions::reads_of(&inferred.bound, starts) == [w]
            {
                candidates.push(inferred.bound);
            }
        }
    }
    candidates.retain(|c| !c.holds_subquery() && !c.reads_outer());
    if candidates.is_empty() {
        return;
    }
    let start = starts[w];
    let Source::Derived(derived) = &mut sources[w] else {
        unreachable!("a subquery in FROM");
    };
    let columns = &derived.columns;
    // One read already is not carried into (`docs/sql-subquery-joins-plan.md`, section 12).
    let Some(blocks) = derived.bound.as_mut() else {
        return;
    };
    let mut any = false;
    match blocks {
        Blocks::One(s) => {
            let mut used = 0;
            for condition in &candidates {
                let Some(into) = into_block(collations, s, condition, start, columns, None) else {
                    continue;
                };
                if used + into.nodes() > MERGE_NODES {
                    continue;
                }
                used += into.nodes();
                any |= put_in(s, into);
            }
        }
        Blocks::Compound(compound) => {
            if compound.window.is_some() {
                return;
            }
            let by = (compound.once > 0).then_some(compound.by.as_slice());
            let mut used = vec![0; compound.arms.len()];
            for condition in &candidates {
                let intos: Option<Vec<Copied>> = (compound.arms.iter())
                    .map(|arm| into_block(collations, arm, condition, start, columns, by))
                    .collect();
                let Some(intos) = intos else {
                    continue;
                };
                if (intos.iter().zip(&used)).any(|(into, used)| used + into.nodes() > MERGE_NODES) {
                    continue;
                }
                for ((arm, into), used) in (compound.arms.iter_mut().zip(intos)).zip(&mut used) {
                    *used += into.nodes();
                    any |= put_in(arm, into);
                }
            }
        }
    }
    if any {
        note::fired(Rule::Carried);
    }
}

/// Where a copy of `condition`, over the block around, the subquery's columns from
/// `start`, of `columns`, goes in `s`, one block of it (section 9's table): nowhere with a
/// `LIMIT`, or where a TEXT column it names is compared in a collation other than its
/// `DISTINCT`'s or `by`'s, a plain `UNION`'s; else, each item it names in its place and
/// folded, where it cannot fail and is no taller than `MERGE_HEIGHT`: a plain block's or a
/// `SELECT DISTINCT`'s `WHERE`, a grouping's `WHERE` for one on a key (`on_a_key`), its
/// `HAVING` for any other; [`Copied::Held`] where one the same is there.
fn into_block(
    collations: &Collations,
    s: &Block,
    condition: &Bound,
    start: usize,
    columns: &[Column],
    by: Option<&[Option<String>]>,
) -> Option<Copied> {
    if s.window.is_some() {
        return None;
    }
    let rules = s.distinct.as_deref().into_iter().chain(by);
    for rule in rules {
        if !in_collations(condition, start, columns, rule) {
            return None;
        }
    }
    let mut copy = condition.clone();
    let place = |p: usize| match &s.output[p - start].value {
        Bound::Column(q) => Placed::Column(*q),
        value => Placed::Value(value),
    };
    if copy.placed(&place) {
        copy.folded(collations);
    }
    if copy.fails() || copy.height() > MERGE_HEIGHT {
        return None;
    }
    let held = |list: &[&Bound]| list.iter().any(|b| b.same(&copy));
    let on_a_key = |copy: &Bound| match &s.group {
        Some(group) => !group.keys.is_empty() && conditions::on_a_key(copy, &group.keys, width(s)),
        None => true,
    };
    if on_a_key(&copy) {
        let list: Vec<&Bound> = s.conjuncts.iter().map(|c| &c.bound).collect();
        return Some(if held(&list) {
            Copied::Held
        } else {
            Copied::Where(copy)
        });
    }
    let having = s.group.as_ref().and_then(|g| g.having.as_ref());
    let list: Vec<&Bound> = match having {
        Some(Bound::Logical {
            op: sqlparse::ast::LogicalOp::And,
            operands,
        }) => operands.iter().collect(),
        Some(one) => vec![one],
        None => Vec::new(),
    };
    Some(if held(&list) {
        Copied::Held
    } else {
        Copied::Having(copy)
    })
}

/// `into` put in `s`: whether something was.
fn put_in(s: &mut Block, into: Copied) -> bool {
    match into {
        Copied::Where(copy) => {
            let reads = conditions::reads_of(&copy, &s.starts);
            s.conjuncts.push(Conjunct::written(copy, None, reads));
            true
        }
        Copied::Having(copy) => {
            let group = s.group.as_mut().expect("a grouping");
            let mut list = group
                .having
                .take()
                .map(index::conjuncts)
                .unwrap_or_default();
            list.push(copy);
            group.having = join::and(list);
            true
        }
        Copied::Held => false,
    }
}

/// Whether every TEXT column of the subquery that `condition` names, the subquery's
/// columns from `start`, of `columns`, is compared, in every comparison of it, by the
/// collation `rule` gives that column (section 9, the collation rule): a `DISTINCT`'s, a
/// plain `UNION`'s or a key's. The forms a condition carried in can take read a value
/// through a comparison or not at all. A loop.
fn in_collations(
    condition: &Bound,
    start: usize,
    columns: &[Column],
    rule: &[Option<String>],
) -> bool {
    let text = |b: &Bound| match b {
        Bound::Column(p) => p
            .checked_sub(start)
            .filter(|&c| c < columns.len() && columns[c].ty() == Type::Text),
        _ => None,
    };
    let compared = |b: &Bound, by: &By| match text(b) {
        Some(c) => matches!(by, By::Index(x) if *x == rule[c]),
        None => true,
    };
    let mut stack = vec![condition];
    while let Some(bound) = stack.pop() {
        let ok = match bound {
            Bound::Compare {
                left, right, by, ..
            } => compared(left, by) && compared(right, by),
            Bound::Between {
                operand,
                low,
                high,
                by,
                ..
            } => {
                compared(operand, &by[0])
                    && compared(operand, &by[1])
                    && compared(low, &by[0])
                    && compared(high, &by[1])
            }
            Bound::In { operand, list, .. } => {
                (list.iter()).all(|(e, by)| compared(operand, by) && compared(e, by))
            }
            _ => true,
        };
        if !ok {
            return false;
        }
        let _ = bound.parts(&mut stack);
    }
    true
}
