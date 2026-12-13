//! Planning a join (`docs/sql-joins-plan.md`): a query whose `FROM` has several sources.
//!
//! - **The sources** are `FROM` read as a flat list, each joined to everything written
//!   before it (section 3), and **the joined row** is their columns side by side in the
//!   order written, whatever the order of the loops: a column of it is a
//!   `Bound::Column` as a column of one table is, so the evaluator does not change.
//! - **Names** (section 4) are found among the sources by the binder: a qualifier among
//!   the names they go by, a bare name among all their columns. An `ON` sees the sources
//!   written before its table, and its table.
//! - **The loops** (section 6): `FROM` is cut at each outer join into runs of
//!   inner-joined tables, which the planner orders ([`choose`](super::choose)); no table
//!   crosses an outer join, and a `CROSS JOIN`'s table stays after those written before
//!   it. A `LEFT` join's table goes after everything before it, and is its group; a
//!   `RIGHT` join's goes before everything before it, which is its group (section 11).
//! - **A conjunct's place** (section 5): each conjunct of an `ON` and of the `WHERE` is
//!   evaluated as soon as the tables it reads have their rows as it must see them: at a
//!   table, before a group (for an outer row, the conjuncts inside it that read none of
//!   its tables), or once a group is finished (a conjunct that reads a table of a group
//!   it is not inside waits for it, and sees its rows or its NULLs).
//! - **The reads** (sections 7 to 9): the first table of the loops is read as a
//!   one-table query's; each later one is held, or looked up through an index whose
//!   ranges are made from each outer row. Every index read is `Ids::Sorted`, so that for
//!   one order of the loops every read gives the same rows in the same order.
//! - **The tail** (section 13): the items, the sort keys, the grouping and `DISTINCT`
//!   are bound against the joined row as for one table; no index is read for an order.

use sqlparse::Span;
use sqlparse::ast::{Expr, LogicalOp};

use super::block::{self, Block, Blocks};
use super::choose::Problem;
use super::estimate::{self, Note, Stepped};
use super::from::{MERGE_HEIGHT, MERGE_NODES};
use super::group;
use super::index;
use super::numbers::Numbers;

use super::query::{Made, Star, Tree, items, selection_of};
use super::{
    Access, Counts, Cx, Fallback, Fell, Fill, Ids, KeyPart, Keyed, KeysHeld, Looking, LoopOrder,
    NewReads, Node, Planned, Range, Reading, Reads, Source, Step, choose, conditions, known,
    numbers, ordering,
};
use crate::engine::Connector;
use crate::model::tables::{Column, Table, Type};
use crate::sql::Error;
use crate::sql::expr::Bound;
use crate::sql::expr::bind::{Around, Binder, Part, Scope};

/// The refusal of an `ON` that must be decided inside a group and reads a table written
/// after it, which only an alias, or a subquery that captures one, can make it read.
pub(in crate::sql) const AFTER_ON: &str =
    "an ON of an outer join, or inside one, that reads a table written after it";

/// How a source of `FROM` is joined to everything written before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::sql) enum Joined {
    /// The first source: nothing is before it.
    First,
    /// `, t`: with no condition.
    Comma,
    /// `CROSS JOIN t`: with no condition, and read after everything written before it.
    Cross,
    /// `[INNER] JOIN t ON e`.
    Inner,
    /// `LEFT [OUTER] JOIN t ON e`: its table a group, filled with NULLs.
    Left,
    /// `RIGHT [OUTER] JOIN t ON e`: everything written before it a group.
    Right,
}

/// A source of `FROM`, as written: its table, the name it goes by, the span of its
/// table's name and of the name it goes by, how it is joined, and its `ON`.
pub(super) struct Written<'q> {
    pub(super) source: Source,
    pub(super) goes_by: String,
    pub(super) name: Span,
    pub(super) at: Span,
    pub(super) joined: Joined,
    pub(super) on: Option<&'q Expr>,
}

/// A part of the loops fixed by the order written (section 6): a run, whose tables the
/// planner orders, or an outer join's table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::sql) enum Segment {
    /// The sources' places in the order written, in that order.
    Run(Vec<usize>),
    Outer(usize),
}

/// A group (section 11): the places of the sources an outer join fills with NULLs, and
/// the place of the join's table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::sql) struct Group {
    pub(in crate::sql) members: Vec<usize>,
    pub(in crate::sql) by: usize,
}

/// The loops' structure, as the order written fixes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::sql) struct Layout {
    /// In the order of the loops, the outermost first.
    pub(in crate::sql) segments: Vec<Segment>,
    /// In the order their joins are written.
    pub(in crate::sql) groups: Vec<Group>,
    /// How each source is joined, in the order written.
    pub(in crate::sql) joined: Vec<Joined>,
}

impl Layout {
    /// The layout of sources joined as `joined` says, in the order written: section 6's
    /// table, a thing written at a time.
    pub(in crate::sql) fn of(joined: &[Joined]) -> Layout {
        let mut segments: Vec<Segment> = Vec::new();
        let mut groups = Vec::new();
        // Whether the last segment is a run an inner join may add to.
        let mut open = false;
        for (w, &j) in joined.iter().enumerate() {
            match j {
                Joined::First | Joined::Comma | Joined::Cross | Joined::Inner => {
                    match segments.last_mut() {
                        Some(Segment::Run(run)) if open => run.push(w),
                        _ => segments.push(Segment::Run(vec![w])),
                    }
                    open = true;
                }
                Joined::Left => {
                    segments.push(Segment::Outer(w));
                    groups.push(Group {
                        members: vec![w],
                        by: w,
                    });
                    open = false;
                }
                Joined::Right => {
                    segments.insert(0, Segment::Outer(w));
                    groups.push(Group {
                        members: (0..w).collect(),
                        by: w,
                    });
                    open = false;
                }
            }
        }
        Layout {
            segments,
            groups,
            joined: joined.to_vec(),
        }
    }

    /// The groups a conjunct is inside (section 5): one of the `ON` of the source at
    /// `on`, or of the `WHERE` for `None`. A `LEFT` or a `RIGHT` join's `ON` is inside its
    /// join's group; any `ON` is inside the group of every `RIGHT` join written after it.
    pub(in crate::sql) fn inside(&self, on: Option<usize>) -> Vec<usize> {
        let Some(w) = on else {
            return Vec::new();
        };
        (self.groups.iter().enumerate())
            .filter(|(_, g)| {
                (g.by == w && matches!(self.joined[w], Joined::Left | Joined::Right))
                    || (g.by > w && self.joined[g.by] == Joined::Right)
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// The order of the loops with each run's tables in the order written.
    pub(in crate::sql) fn written(&self) -> Vec<usize> {
        let mut order = Vec::new();
        for segment in &self.segments {
            match segment {
                Segment::Run(run) => order.extend(run),
                Segment::Outer(t) => order.push(*t),
            }
        }
        order
    }

    /// The second layout (`docs/sql-proofs-plan.md`, section 15), where it differs from
    /// this one: each table of a run written after a `LEFT` join's table put in the run
    /// before that table, where it is joined by `JOIN` or a comma (a `CROSS JOIN` keeps its
    /// place) and no conjunct of its own `ON`, among `conjuncts`, reads the `LEFT` join's
    /// table; none where a `RIGHT` join is written. `(a LEFT JOIN b ON p) JOIN c ON q` gives
    /// the rows of `(a JOIN c ON q) LEFT JOIN b ON p` where `q` reads no column of `b`: the
    /// inner join keeps or multiplies a row of `a` whatever `b` gave it. The sources, their
    /// groups and every expression are as written: only the segments move.
    pub(in crate::sql) fn crossed(&self, conjuncts: &[Conjunct]) -> Option<Layout> {
        if self.joined.contains(&Joined::Right) {
            return None;
        }
        let mut segments = self.segments.clone();
        let mut changed = false;
        for i in 1..segments.len().saturating_sub(1) {
            let Segment::Outer(t) = segments[i] else {
                continue;
            };
            let (Segment::Run(_), Segment::Run(after)) = (&segments[i - 1], &segments[i + 1])
            else {
                continue;
            };
            let reads_t =
                |m: usize| (conjuncts.iter()).any(|c| c.on == Some(m) && c.reads.contains(&t));
            let (moved, kept): (Vec<usize>, Vec<usize>) = (after.iter()).partition(|&&m| {
                matches!(self.joined[m], Joined::Inner | Joined::Comma) && !reads_t(m)
            });
            if moved.is_empty() {
                continue;
            }
            changed = true;
            if let Segment::Run(before) = &mut segments[i - 1] {
                before.extend(moved);
            }
            segments[i + 1] = Segment::Run(kept);
        }
        if !changed {
            return None;
        }
        segments.retain(|s| !matches!(s, Segment::Run(run) if run.is_empty()));
        Some(Layout {
            segments,
            groups: self.groups.clone(),
            joined: self.joined.clone(),
        })
    }

    /// Whether `order`, sources' places in the order of the loops, is one the layout
    /// allows: each segment's tables in its place, a run's in any order but that a
    /// `CROSS JOIN`'s table comes after every table of its run written before it.
    pub(in crate::sql) fn allows(&self, order: &[usize]) -> bool {
        let mut at = 0;
        for segment in &self.segments {
            let members = match segment {
                Segment::Run(run) => run.as_slice(),
                Segment::Outer(t) => std::slice::from_ref(t),
            };
            let Some(part) = order.get(at..at + members.len()) else {
                return false;
            };
            let mut sorted = part.to_vec();
            sorted.sort_unstable();
            if sorted != members {
                return false;
            }
            for (k, &t) in part.iter().enumerate() {
                if self.joined[t] == Joined::Cross
                    && members.iter().any(|&m| m < t && !part[..k].contains(&m))
                {
                    return false;
                }
            }
            at += members.len();
        }
        at == order.len()
    }
}

/// A conjunct of an `ON` or of the `WHERE`, bound: the place of the source whose `ON`
/// it is (`None` for the `WHERE`'s), and the places of the sources it reads; and what the
/// rewrite of the conditions made of it (`docs/sql-conditions-plan.md`, sections 8 and 9).
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) struct Conjunct {
    pub(in crate::sql) bound: Bound,
    pub(in crate::sql) on: Option<usize>,
    pub(in crate::sql) reads: Vec<usize>,
    /// Whether it was inferred: then it is in the plan where it is at a table, as a
    /// written one is (a range of a read, a value of a lookup, or a conjunct of the
    /// table's `filter` or `joining`), so that what the estimate counts there is applied;
    /// one that waits for a group, or stands before one, is in no fill.
    pub(in crate::sql) inferred: bool,
    /// Its family: the place in the list of the written condition of constants that it
    /// is, or that it copies, where a copy was made.
    pub(in crate::sql) family: Option<usize>,
    /// An equality's class, written or inferred, among the join's.
    pub(in crate::sql) class: Option<usize>,
    /// The sources it waits for besides those it reads (`docs/sql-proofs-plan.md`, section
    /// 13): a conjunct that can fail of an outer join made inner, which is placed at the
    /// latest of them all, and there as a joining conjunct, evaluated after the `ON`'s
    /// conjuncts placed with it, on no more rows than the outer join evaluated it on.
    pub(in crate::sql) waits: Vec<usize>,
}

impl Conjunct {
    /// A conjunct written, as the rewrite found it.
    pub(in crate::sql) fn written(bound: Bound, on: Option<usize>, reads: Vec<usize>) -> Self {
        Self {
            bound,
            on,
            reads,
            inferred: false,
            family: None,
            class: None,
            waits: Vec::new(),
        }
    }

    /// The sources whose rows it must see before it is evaluated: those it reads, and
    /// those it waits for.
    pub(in crate::sql) fn needs(&self) -> impl Iterator<Item = usize> + '_ {
        self.reads.iter().chain(&self.waits).copied()
    }
}

/// Where in the loops a conjunct is evaluated (section 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::sql) enum Place {
    /// At the source at this position of the loops, for each of its rows tried.
    At(usize),
    /// For each outer row that reaches this group, before its first table is tried.
    Before(usize),
    /// On the joined row once this group is finished, its rows or its NULLs in place.
    Waits(usize),
}

/// Each conjunct's place in the loops of `order`, sources' places in the order of the
/// loops (section 5): the first place where every table it reads has its row as the
/// conjunct must see it.
pub(in crate::sql) fn places(
    layout: &Layout,
    order: &[usize],
    conjuncts: &[Conjunct],
) -> Vec<Place> {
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
    // Among groups that end at one position, the inner first: the fewer members.
    let rank = |g: usize| {
        1 + (0..layout.groups.len())
            .filter(|&o| {
                spans[o].1 == spans[g].1
                    && layout.groups[o].members.len() < layout.groups[g].members.len()
            })
            .count()
    };
    conjuncts
        .iter()
        .map(|c| {
            let inside = layout.inside(c.on);
            // The latest place among the tables it reads: (position, 0) at a table's
            // own place, (position, rank) once a group ending there is finished.
            let mut latest: Option<(usize, usize, Option<usize>)> = None;
            for r in c.needs() {
                let waits = (0..layout.groups.len())
                    .filter(|g| !inside.contains(g) && layout.groups[*g].members.contains(&r))
                    .map(|g| (spans[g].1, rank(g), Some(g)))
                    .max();
                let place = waits.unwrap_or((position[r], 0, None));
                if latest.is_none_or(|l| (place.0, place.1) > (l.0, l.1)) {
                    latest = Some(place);
                }
            }
            let innermost =
                (inside.iter().copied()).min_by_key(|&g| layout.groups[g].members.len());
            if let Some(g) = innermost
                && latest.is_none_or(|l| l.0 < spans[g].0)
            {
                return Place::Before(g);
            }
            match latest {
                None => Place::At(0),
                Some((_, _, Some(g))) => Place::Waits(g),
                Some((p, _, None)) => Place::At(p),
            }
        })
        .collect()
}

/// `conjuncts` joined by `AND`, in the order given: `None` for none.
pub(in crate::sql) fn and(mut conjuncts: Vec<Bound>) -> Option<Bound> {
    match conjuncts.len() {
        0 => None,
        1 => conjuncts.pop(),
        _ => Some(Bound::Logical {
            op: LogicalOp::And,
            operands: conjuncts,
        }),
    }
}

/// The bind half of `tree`, a `SELECT` and its tail, which [`check`](super::query::check)
/// has let through and found `grouped` or not, on the sources `written`, two or more, with
/// `around` it: the items, each `ON`, the `WHERE` and the tail bound against the joined
/// row, and the conjuncts listed, each with the sources it reads. Gives what
/// `query::planned` gives; [`read`] chooses the loops.
pub(super) fn planned<C: Connector>(
    cx: &Cx<'_, C>,
    tree: Tree<'_>,
    grouped: bool,
    written: Vec<Written<'_>>,
    around: Around<'_>,
) -> Result<Planned, Error> {
    let (tx, text) = (cx.tx, cx.text);
    let select = tree.select;
    let collations = tx.db().collations();
    let mut columns: Vec<Column> = Vec::new();
    let mut starts = Vec::with_capacity(written.len());
    for w in &written {
        starts.push(columns.len());
        columns.extend(w.source.columns());
    }
    let len = |i: usize| starts.get(i + 1).copied().unwrap_or(columns.len()) - starts[i];
    let scopes: Vec<Scope<'_>> = (written.iter().enumerate())
        .map(|(i, w)| Scope {
            goes_by: &w.goes_by,
            start: starts[i],
            len: len(i),
        })
        .collect();
    let stars: Vec<Star<'_>> = (written.iter().enumerate())
        .map(|(i, w)| Star {
            goes_by: &w.goes_by,
            start: starts[i],
            len: len(i),
            span: w.name,
        })
        .collect();
    let joined: Vec<Joined> = written.iter().map(|w| w.joined).collect();
    let layout = Layout::of(&joined);
    let mut binder = Binder::joined(collations, &columns, scopes, cx.params, around, cx);
    if grouped {
        binder.grouping();
    }
    let mut made = Made::new(select);
    binder.part(Part::Item);
    for item in &select.projection {
        items(
            &mut binder,
            collations,
            text,
            &columns,
            &stars,
            item,
            &mut made,
        )?;
    }
    // Each `ON`, from left to right, seeing the sources up to its own.
    binder.part(Part::On);
    let mut ons: Vec<Option<Bound>> = vec![None; written.len()];
    for (w, source) in written.iter().enumerate() {
        let Some(on) = source.on else {
            continue;
        };
        binder.see(w + 1);
        let typed = binder.bind(on).map_err(|e| *e)?;
        if !matches!(typed.ty, None | Some(Type::Boolean)) {
            return Err(Error::Type {
                what: "`ON` takes a BOOLEAN",
                found: vec![typed.ty],
                span: on.span,
            });
        }
        // An `ON` inside a group decides which rows of it match, so it is evaluated inside
        // the group: a table written after it has no row there yet. Its own names see no
        // such table; an alias of an item on one can, and is refused, as SQLite refuses it
        // (`ON clause references tables to its right`).
        let after = starts.get(w + 1).copied().unwrap_or(columns.len());
        if !layout.inside(Some(w)).is_empty()
            && typed.bound.columns().into_iter().any(|p| p >= after)
        {
            return Err(Error::Invalid {
                what: AFTER_ON,
                span: on.span,
            });
        }
        ons[w] = Some(*typed.bound);
    }
    binder.see(written.len());
    binder.part(Part::Where);
    let filter = match &select.selection {
        Some(selection) => Some(selection_of(&mut binder, selection)?),
        None => None,
    };
    let tail = group::rest(binder, collations, tree, grouped, made.distinct.is_some())?;
    // The conjuncts: each `ON`'s in the order written, then the `WHERE`'s.
    let mut conjuncts = Vec::new();
    for (w, on) in ons.into_iter().enumerate() {
        if let Some(on) = on {
            block::push_conjuncts(&mut conjuncts, on, Some(w), &starts);
        }
    }
    if let Some(filter) = filter {
        block::push_conjuncts(&mut conjuncts, filter, None, &starts);
    }
    let Made {
        output,
        distinct,
        origins,
        spans,
    } = made;
    let block = Block {
        sources: written.into_iter().map(|w| w.source).collect(),
        starts,
        joined,
        conjuncts,
        output,
        distinct,
        group: tail.group,
        order: tail.order,
        window: tail.window,
        by_row_id: false,
        ordered: false,
        merged_runs: Vec::new(),
    };
    Ok(Planned {
        blocks: Blocks::One(Box::new(block)),
        origins,
        spans,
    })
}

/// The reads of `block`, of two sources or more, in `cx` (sections 6 to 11): its
/// conjuncts rewritten where the choices say (`docs/sql-conditions-plan.md`, section 3),
/// the sources' lengths read where a choice needs them, then the order of the loops and
/// each table's read, as the choices give them or the estimate chooses them. Where it is
/// `estimated`, its plan holds the estimate of its loops as they are read, and each step
/// its own (`docs/sql-estimate-plan.md`, section 5). Not inlined: what it holds is not
/// under a subquery's reads.
#[inline(never)]
pub(super) fn read<C: Connector>(
    cx: &Cx<'_, C>,
    block: Block,
    estimated: bool,
    once: bool,
) -> Result<Node, Error> {
    let (tx, choices) = (cx.tx, cx.choices);
    let collations = tx.db().collations();
    // The scope's facts the keys are read through (`docs/sql-ordered-reads-plan.md`, section
    // 3), read before the block is taken apart.
    let facts = known::facts_asked(cx.choices, &block);
    let Block {
        sources,
        starts,
        joined,
        mut conjuncts,
        output,
        distinct,
        group,
        order,
        window,
        ordered,
        ..
    } = block;
    let written = Layout::of(&joined);
    // A set made of a subquery is a source no order a test gives names
    // (`docs/sql-subquery-joins-plan.md`, assumption 18): it goes after those it names, as it
    // is written after them.
    let given_order = match &choices.order {
        LoopOrder::Given(order) if order.len() < sources.len() => {
            let missing: Vec<usize> = (0..sources.len()).filter(|w| !order.contains(w)).collect();
            Some(LoopOrder::Given(
                order.iter().copied().chain(missing).collect(),
            ))
        }
        _ => None,
    };
    let loop_order = given_order.as_ref().unwrap_or(&choices.order);
    conditions::joined(
        &mut conjuncts,
        &written,
        &starts,
        (choices.rewrites(), choices.proofs()),
        choices.filter_order(),
    );
    // A join's `HAVING`, which stays, a list of its own (`docs/sql-filter-order-plan.md`,
    // section 5).
    let mut group = group;
    if let Some(group) = &mut group {
        conditions::having_ordered(group, choices.filter_order());
    }
    // Every list of a step and a fill is made of the written ones in this order.
    debug_assert!(
        conditions::in_order_evaluated(
            conjuncts.iter().filter(|c| !c.inferred).map(|c| &c.bound),
            choices.filter_order()
        ),
        "a list out of the order evaluated: {conjuncts:?}"
    );
    // The second layout (`docs/sql-proofs-plan.md`, section 15): with the proofs, and for an
    // order given that only it allows.
    let given_needs = matches!(loop_order, LoopOrder::Given(o) if !written.allows(o));
    let second = match choices.proofs() || given_needs {
        true => written.crossed(&conjuncts),
        false => None,
    };
    // Inside a subquery in `FROM` the choices' lengths are not its own, and an estimate
    // reads them under any order and reads given.
    let needs_lengths = estimated
        || choices.order == LoopOrder::Chosen
        || choices.reads == Reads::Chosen
        || choices.counted() != Counts::Never;
    let mut numbers = match (cx.lengths(), needs_lengths) {
        (Some(_), _) | (None, true) => numbers::gather(cx, &sources)?,
        (None, false) => Numbers::unread(sources.len(), cx.choices.tuned(), cx.choices.new_reads()),
    };
    // A held row priced by the columns the join names of its table
    // (`docs/sql-new-reads-plan.md`, section 13).
    let new_reads = choices.new_reads();
    if new_reads.named && new_reads.named_bytes {
        let names = (&output[..], &order[..], group.as_ref());
        numbers.row_bytes = block::row_bytes((&sources, &starts), &conjuncts, names);
    }
    // Each table's read over its own conjuncts, picked once for every order weighed, its
    // ranges counted where the choices say (`docs/sql-counts-plan.md`, sections 5 and 6);
    // again for the second layout only where its own conjuncts differ.
    let bounds: Vec<&Bound> = conjuncts.iter().map(|c| &c.bound).collect();
    let families: Vec<Option<usize>> = conjuncts.iter().map(|c| c.family).collect();
    let picks_of = |layout: &Layout| {
        let own = choose::own_conjuncts(layout, &conjuncts, sources.len());
        let own_lists = numbers::Own {
            conjuncts: &bounds,
            families: &families,
            own: &own,
        };
        let picks = numbers::picks(
            tx, choices, &sources, &starts, own_lists, &numbers, collations,
        );
        picks.map(|picks| (own, picks))
    };
    let (own, picks) = picks_of(&written)?;
    let second_picks = match &second {
        Some(second) if choose::own_conjuncts(second, &conjuncts, sources.len()) != own => {
            Some(picks_of(second)?.1)
        }
        Some(_) => Some(picks.clone()),
        None => None,
    };
    let problem = Problem::new(
        &sources,
        &starts,
        &written,
        &conjuncts,
        &numbers,
        collations,
        picks.clone(),
    );
    let other = (second.as_ref())
        .zip(second_picks.clone())
        .map(|(second, picks)| {
            Problem::new(
                &sources, &starts, second, &conjuncts, &numbers, collations, picks,
            )
        });
    // The layout and the loops: with the order chosen, each layout's best, the cheaper
    // taken, the written one of equal costs; with the order written, the written layout's;
    // with an order given, the first layout that allows it.
    let (layout, problem, loops) = match (loop_order, &other) {
        (LoopOrder::Chosen, Some(crossed)) => {
            let (a, b) = (problem.order(), crossed.order());
            if crossed.costed(&b).0 < problem.costed(&a).0 {
                (second.as_ref().expect("the second layout"), crossed, b)
            } else {
                (&written, &problem, a)
            }
        }
        (LoopOrder::Chosen, None) => (&written, &problem, problem.order()),
        (LoopOrder::Written, _) => (&written, &problem, written.written()),
        (LoopOrder::Given(order), _) if written.allows(order) => {
            (&written, &problem, order.clone())
        }
        (LoopOrder::Given(order), Some(crossed)) => {
            let second = second.as_ref().expect("the second layout");
            assert!(second.allows(order), "an order the runs allow: {order:?}");
            (second, crossed, order.clone())
        }
        (LoopOrder::Given(order), None) => panic!("an order the runs allow: {order:?}"),
    };
    if !std::ptr::eq(layout, &written) {
        crate::sql::exec::note::fired(crate::sql::exec::note::Rule::Crossed);
    }
    #[cfg(test)]
    crate::sql::exec::note::estimated(problem.costed(&loops).0);
    let looked_up = match choices.reads {
        Reads::Chosen => problem.reads(&loops),
        Reads::Held => vec![false; sources.len()],
        Reads::Lookups => vec![true; sources.len()],
    };
    // The picks of the layout taken, which `steps` plans through as the estimate costed
    // them.
    let sorted_picks = match std::ptr::eq(layout, &written) {
        true => picks.clone(),
        false => second_picks.clone().expect("the second layout's picks"),
    };
    // The loops read in their keys' order (`docs/sql-ordered-reads-plan.md`, sections 4 to
    // 6), weighed against the cheapest loops sorted, these, where the block asks: decided in
    // a function of its own, which hands back a box, so that this frame holds one slot.
    let in_order = choices.in_order();
    let asks = in_order.joins
        && !order.is_empty()
        && group.is_none()
        && distinct.is_none()
        && !ordered
        && choices.reads == Reads::Chosen;
    let joined_block = ordering::Joined {
        sources: &sources,
        starts: &starts,
        conjuncts: &conjuncts,
        numbers: &numbers,
        collations,
    };
    let asked = window.filter(|_| asks).map(|window| ordering::Asked {
        keys: &order,
        end: window.wanted() as f64,
        facts: &facts,
    });
    let sorted = Sorted {
        written: &written,
        second: second.as_ref(),
        own: &own,
        picks: &picks,
        second_picks: second_picks.as_deref(),
        layout,
        problem,
        loops: &loops,
        given: *loop_order != LoopOrder::Chosen,
    };
    let taken = match asked {
        Some(asked) => ordered_loops(cx, joined_block, &sorted, asked)?,
        None => None,
    };
    // The loops as they are planned: in their keys' order where a way was taken, else the
    // cheapest loops sorted.
    let (plan_layout, plan_problem, plan_loops, plan_looked_up, plan_picks) = match &taken {
        Some(t) => (
            t.layout,
            &t.problem,
            &t.way.order[..],
            &t.way.looked_up[..],
            &t.way.picks[..],
        ),
        None => (
            layout,
            problem,
            &loops[..],
            &looked_up[..],
            &sorted_picks[..],
        ),
    };
    // The estimate of the loops as they are read: by the reads a test gives, where it
    // gives them; in their keys' order, costed at the rows expected.
    let costing = estimated.then(|| match &taken {
        Some(t) => t.way.costing.clone(),
        None => {
            let given = (choices.reads != Reads::Chosen).then_some(looked_up.as_slice());
            problem.costed_as(&loops, given)
        }
    });
    let width: usize = sources.iter().map(Source::width).sum();
    let estimate = match &costing {
        Some(costing) => {
            let tail = estimate::Tail {
                group: group.as_ref(),
                distinct: distinct.is_some(),
                output: &output,
                order: &order,
                window,
            };
            let values = |p| (p < width).then(|| plan_problem.guess().values(p));
            let mut estimate =
                estimate::block(costing.rows, costing.cost, costing.whole, tail, values);
            // What its uncorrelated subqueries and its subqueries in `FROM` cost, once
            // each, where it runs once (`docs/sql-estimate-plan.md`, section 7).
            if once {
                let mut roots = (conjuncts.iter().map(|c| &c.bound))
                    .chain(output.iter().map(|o| &o.value))
                    .chain(order.iter().map(|k| &k.value))
                    .chain(group.iter().flat_map(|g| {
                        (g.keys.iter().map(|k| &k.value))
                            .chain(g.aggregates.iter().filter_map(|a| a.arg.as_ref()))
                            .chain(g.having.as_ref())
                    }));
                let runs = estimate::subquery_costs(&mut roots, false);
                estimate.pay_once(runs + estimate::derived_costs(&sources));
            }
            Note::joined(estimate)
        }
        None => Note::NONE,
    };
    let stepped: Vec<Stepped> = match &costing {
        Some(costing) => (costing.steps.iter())
            .map(|(outer, c)| {
                Stepped {
                    outer: *outer,
                    read: c.gathered,
                    word: c.word,
                    kept: c.rows,
                    cost: c.cost,
                    each: c.each,
                    keyed: c.keyed,
                    values: c.kept,
                }
                .sound()
            })
            .collect(),
        None => vec![Stepped::NONE; plan_loops.len()],
    };
    // The inferred conditions no scope wrote: one may be the same as a conjunct another
    // scope wrote, which is in a fill where it stands.
    #[cfg(test)]
    let inferred: Vec<Bound> = (conjuncts.iter())
        .filter(|c| c.inferred)
        .filter(|c| {
            !conjuncts
                .iter()
                .any(|w| !w.inferred && w.bound.same(&c.bound))
        })
        .map(|c| c.bound.clone())
        .collect();
    // For the tests, the index of each table's own read the estimate costed.
    #[cfg(test)]
    let costed: Vec<Option<String>> = (0..sources.len())
        .map(|w| {
            (plan_problem.own_read(w)).map(|p| match p.instead {
                Some(_) => "a read in its place".to_string(),
                None => p.index.clone(),
            })
        })
        .collect();
    let scanned = choices.reads == Reads::Held;
    // The first step in its index's order, and its chain's links, where a way was taken.
    let first = taken.as_ref().map(|t| InOrderAt {
        index: t.way.index.as_str(),
        ids: in_order_ids(t.way.descending),
        chain: &t.way.chain,
    });
    // The lookups kept by their values, as the estimate decided them
    // (`docs/sql-new-reads-plan.md`, section 6).
    let plan_kept = plan_problem.kept_lookups(plan_loops, plan_looked_up);
    let laid_out = Laid {
        layout: plan_layout,
        loops: plan_loops,
        looked_up: plan_looked_up,
        kept: &plan_kept,
        picks: plan_picks,
    };
    let (reads, fills) = readings(
        laid_out,
        &conjuncts,
        &sources,
        &starts,
        scanned,
        collations,
        first,
        choices.new_reads(),
    );
    // The fallback's reads, the cheapest loops sorted's, each with its source's place among
    // the loops in order.
    let keys_held = match &taken {
        Some(t) => {
            let sorted_kept = problem.kept_lookups(&loops, &looked_up);
            let sorted = Laid {
                layout,
                loops: &loops,
                looked_up: &looked_up,
                kept: &sorted_kept,
                picks: &sorted_picks,
            };
            let held = fallback_of(choices, joined_block, sorted, t, t.way.held);
            #[cfg(test)]
            if let Fallback::Loops { fills, .. } = &held.fallback {
                for fill in fills {
                    conditions::kept_out(&inferred, fill.before.as_ref());
                    conditions::kept_out(&inferred, fill.after.as_ref());
                }
            }
            Some(held)
        }
        None => None,
    };
    // What a lookup read a batch at a time is weighed by (`docs/sql-new-reads-plan.md`,
    // section 7): the rows expected to reach each step, whether its lookup gives one row a
    // value at most, and its table's length.
    let batching = (choices.new_reads().batched && keys_held.is_none()).then(|| {
        let lengths: Vec<u64> = plan_loops.iter().map(|&w| numbers.lengths[w]).collect();
        (lengths, plan_problem.batching(plan_loops, plan_looked_up))
    });
    // The sources, each moved to its step: none is cloned.
    let mut moved: Vec<Option<Source>> = sources.into_iter().map(Some).collect();
    let mut steps: Vec<Step> = (plan_loops.iter().zip(reads))
        .map(|(&w, read)| Step {
            source: moved[w].take().expect("each source once"),
            start: starts[w],
            read,
            estimate: Stepped::NONE,
        })
        .collect();
    // What a set's search reads, for its rule when the read opens
    // (`docs/sql-heuristics-plan.md`, section 5): each made read's and lookup's sets.
    if choices.tuned().searches {
        for (step, &w) in steps.iter_mut().zip(plan_loops) {
            price_reading(&mut step.read, &step.source, &numbers, w);
        }
    }
    // One pick, used twice (`docs/sql-counts-plan.md`, section 12): each table read through
    // an index over its own conjuncts reads the one the estimate costed.
    #[cfg(test)]
    for (step, &w) in steps.iter().zip(plan_loops) {
        if let (
            Reading::Held {
                access: Access::Index { index, .. },
                ..
            },
            Some(costed),
        ) = (&step.read, &costed[w])
        {
            assert_eq!(
                index, costed,
                "a step's read is the one the estimate costed"
            );
        }
    }
    for (step, stepped) in steps.iter_mut().zip(stepped) {
        step.estimate = stepped;
    }
    // No inferred condition is in a fill (`docs/sql-conditions-plan.md`, "After the
    // review"): at a table it is evaluated where no read takes it.
    #[cfg(test)]
    for fill in &fills {
        conditions::kept_out(&inferred, fill.before.as_ref());
        conditions::kept_out(&inferred, fill.after.as_ref());
    }
    let new_reads = choices.new_reads();
    let names = (&output[..], &order[..], group.as_ref());
    let on = (new_reads.named, new_reads.alone);
    block::name_join(on, &mut steps, (&fills, keys_held.as_deref()), names);
    // One lookup read a batch at a time (`docs/sql-new-reads-plan.md`, section 7), once the
    // steps, their fills and their reads alone are known.
    if let Some((lengths, outer)) = &batching {
        batch_first(&mut steps, &fills, new_reads, (lengths, outer));
    }
    Ok(Node::Join {
        steps,
        fills,
        output,
        order,
        window,
        group: group.map(Box::new),
        distinct,
        keys_held,
        estimate,
    })
}

/// Marks the first of `steps` worth reading a batch at a time (`docs/sql-new-reads-plan.md`,
/// section 7), with `new_reads`, its table's length, and the outer rows expected to reach it and
/// whether its lookup gives one row a value at most (`numbers`, by place in the loops): a lookup
/// whose ids are sorted (not a chain's link), not kept by its values (section 6 wins; one whose
/// values pass `KEPT_LOOKUPS` and that would be batched is not kept: `Problem::kept_cost`), not
/// read alone (it has no rows to batch: section 14), in no group that starts before it and at
/// the start of none that goes past it; with the margin on, where `choose::batch_worth` says
/// (its table of `BATCH_LENGTH` rows, `BATCH_FIRST` outer rows, one row a value: gate 2), and
/// with it off wherever it may be. At most one a join, so that the loops are cut once.
fn batch_first(
    steps: &mut [Step],
    fills: &[Fill],
    new_reads: super::NewReads,
    (lengths, numbers): (&[u64], &[(f64, bool)]),
) {
    for q in 1..steps.len() {
        let grouped =
            (fills.iter()).any(|f| (f.first < q && q <= f.last) || (f.first == q && f.last > q));
        let step = &mut steps[q];
        let Reading::Lookup {
            index,
            ids: Ids::Sorted,
            looking,
            ..
        } = &mut step.read
        else {
            continue;
        };
        let alone = match &step.source {
            Source::Table(_, alias) => alias.alone().is_some_and(|a| a.index == *index),
            _ => true,
        };
        if grouped || alone || looking.kept {
            continue;
        }
        let worth = match new_reads.margin {
            false => true,
            true => numbers.get(q).is_some_and(|&(outer, one_row)| {
                super::choose::batch_worth(new_reads, lengths[q] as f64, outer, one_row)
            }),
        };
        if worth {
            looking.batch = true;
            return;
        }
    }
}

/// The cheapest loops sorted of a join (`docs/sql-ordered-reads-plan.md`, section 5), and
/// what they were chosen among: the written layout, the second where there is one, each's
/// own conjuncts (the written one's) and picks; the layout taken, its problem, the order of
/// its loops, and whether that order is a test's.
struct Sorted<'a> {
    written: &'a Layout,
    second: Option<&'a Layout>,
    own: &'a [Vec<usize>],
    picks: &'a [Option<numbers::OwnRead>],
    second_picks: Option<&'a [Option<numbers::OwnRead>]>,
    layout: &'a Layout,
    problem: &'a Problem<'a>,
    loops: &'a [usize],
    given: bool,
}

/// Loops read in their keys' order, as [`ordered_loops`] took them: the way, its fallback,
/// its layout, and the problem of its picks.
struct Taken<'a> {
    way: ordering::Way,
    kept: Kept,
    layout: &'a Layout,
    problem: Problem<'a>,
}

/// The loops of a join `joined` read in their keys' order, `asked`, where a way is taken
/// (`docs/sql-ordered-reads-plan.md`, sections 4 to 6): weighed against `sorted`, the
/// cheapest loops sorted, over the layouts weighed (the written one first, and the second
/// where there is one; or the one an order a test gives is of, its order kept); and its
/// fallback, the cheapest loops sorted where no conjunct holds a subquery and the
/// conjuncts are within the measure, else, by the heuristic, the same loops sorted (with
/// the margin off, nothing weighed); `None` where no way is taken or none of the two can
/// be had. Not inlined, and boxed: the frame of `read`, which calls it, holds one slot.
#[inline(never)]
fn ordered_loops<'a, C: Connector>(
    cx: &Cx<'_, C>,
    joined: ordering::Joined<'a>,
    sorted: &Sorted<'a>,
    asked: ordering::Asked<'_>,
) -> Result<Option<Box<Taken<'a>>>, Error> {
    let in_order = cx.choices.in_order();
    let second_own =
        (sorted.second).map(|s| choose::own_conjuncts(s, joined.conjuncts, joined.sources.len()));
    let written = ordering::Laid {
        layout: sorted.written,
        own: sorted.own,
        picks: sorted.picks,
    };
    let second = (sorted.second)
        .zip(second_own.as_deref())
        .zip(sorted.second_picks)
        .map(|((layout, own), picks)| ordering::Laid { layout, own, picks });
    let mut laid: Vec<ordering::Laid<'_>> = Vec::new();
    match (sorted.given, second) {
        (false, second) => laid.extend(std::iter::once(written).chain(second)),
        (true, Some(second)) if !std::ptr::eq(sorted.layout, sorted.written) => laid.push(second),
        (true, _) => laid.push(written),
    }
    // The layouts weighed, in the order of `laid`.
    let layouts: Vec<&'a Layout> = match sorted.given {
        true => vec![sorted.layout],
        false => std::iter::once(sorted.written)
            .chain(sorted.second)
            .collect(),
    };
    let given = sorted.given.then_some(sorted.loops);
    let cheapest = sorted.problem.costed_as(sorted.loops, None);
    let bar = (cheapest.cost, cheapest.rows);
    // With no second list, the loops in order fall back on themselves alone (section 6).
    let same = !second_list(joined.conjuncts);
    if same && !in_order.same_loops {
        return Ok(None);
    }
    let Some(way) = ordering::best(cx, joined, &laid, asked, bar, given, same)? else {
        return Ok(None);
    };
    let layout = layouts[way.layout];
    let mut problem = Problem::new(
        joined.sources,
        joined.starts,
        layout,
        joined.conjuncts,
        joined.numbers,
        joined.collations,
        way.picks.clone(),
    );
    // A chain's links looked up through their indexes, priced as the same loops sorted read
    // them: their ids sorted (section 7).
    for link in &way.chain {
        problem.chain(link.source, &link.index, false);
    }
    // `best` weighed each way by the heuristic where the fallback is the same loops.
    debug_assert!(
        !same || !in_order.margin || ordering::same_loops_within(&problem, &way, bar.0),
        "a way within the same loops' heuristic"
    );
    let kept = match same {
        false => Kept::Loops,
        true => Kept::Same,
    };
    Ok(Some(Box::new(Taken {
        way,
        kept,
        layout,
        problem,
    })))
}

/// How loops in their keys' order, `taken`, of a join `joined`, holding `count` keys, give
/// up (`docs/sql-ordered-reads-plan.md`, section 6): past their budget, the same loops
/// sorted, or `sorted`'s reads, the cheapest loops sorted, each with its source's place
/// among the loops in order. Not inlined: each conjunct is cloned into the second list here.
#[inline(never)]
fn fallback_of(
    choices: &crate::sql::plan::Choices,
    joined: ordering::Joined<'_>,
    sorted: Laid<'_>,
    taken: &Taken<'_>,
    count: usize,
) -> Box<KeysHeld> {
    let fallback = match taken.kept {
        Kept::Same => Fallback::Same,
        Kept::Loops => {
            let (reads, fills) = readings(
                sorted,
                joined.conjuncts,
                joined.sources,
                joined.starts,
                false,
                joined.collations,
                None,
                choices.new_reads(),
            );
            let order = &taken.way.order;
            let mut steps: Vec<Fell> = (sorted.loops.iter().zip(reads))
                .map(|(&s, read)| Fell {
                    source: order.iter().position(|&o| o == s).expect("a source"),
                    read,
                })
                .collect();
            if choices.tuned().searches {
                for (fell, &s) in steps.iter_mut().zip(sorted.loops) {
                    price_reading(&mut fell.read, &joined.sources[s], joined.numbers, s);
                }
            }
            Fallback::Loops { steps, fills }
        }
    };
    Box::new(KeysHeld {
        count,
        budget: taken.way.budget,
        fallback,
    })
}

/// Which fallback loops in their keys' order have (`docs/sql-ordered-reads-plan.md`,
/// section 6).
#[derive(Clone, Copy)]
enum Kept {
    /// The cheapest loops sorted, a second list of reads.
    Loops,
    /// The same loops, sorted.
    Same,
}

/// Whether a second list of reads may be made of `conjuncts` (`docs/sql-ordered-reads-plan.md`,
/// sections 6 and 16): none holds a subquery, whose whole plan a copy would hold again, and
/// they are within `MERGE_NODES` and `MERGE_HEIGHT`, measured before anything is cloned.
fn second_list(conjuncts: &[Conjunct]) -> bool {
    let mut nodes = 0;
    for c in conjuncts {
        if c.bound.holds_subquery() || c.bound.height() > MERGE_HEIGHT {
            return false;
        }
        nodes += c.bound.nodes();
        if nodes > MERGE_NODES {
            return false;
        }
    }
    true
}

/// What a set's search reads in `read`, a step's of `source`, the source at `w` of the
/// block whose numbers are `numbers`, for its rule when the read opens
/// (`docs/sql-heuristics-plan.md`, section 5): a made read's and a lookup's sets.
fn price_reading(read: &mut Reading, source: &Source, numbers: &Numbers, w: usize) {
    let Source::Table(table, _) = source else {
        return;
    };
    let (index, values) = match read {
        Reading::Held {
            access: Access::Made { index, values, .. },
            ..
        }
        | Reading::Lookup { index, values, .. } => (index, values),
        Reading::Held { .. } => return,
    };
    let analysed = numbers.statistics.get(w).and_then(Option::as_ref);
    let rows_a_value =
        (choose::rows_a_value(analysed, index, 1)).unwrap_or(choose::ROWS_A_VALUE as f64);
    index::price_sets(values, table, index, rows_a_value);
}

/// Ids read in an index's order, backwards where `descending`.
fn in_order_ids(descending: bool) -> Ids {
    match descending {
        true => Ids::InReverseOrder,
        false => Ids::InIndexOrder,
    }
}

/// Loops read in their keys' order as [`readings`] plans them
/// (`docs/sql-ordered-reads-plan.md`, sections 4 and 7): the index the first table is read
/// in the order of, its ids, and the links of its chain.
#[derive(Clone, Copy)]
struct InOrderAt<'a> {
    index: &'a str,
    ids: Ids,
    chain: &'a [ordering::Link],
}

/// The loops as [`readings`] plans them: their layout, the order of the loops, whether each
/// source, in the order written, is looked up, and each table's read over its own
/// conjuncts as the gather picked it.
#[derive(Clone, Copy)]
struct Laid<'a> {
    layout: &'a Layout,
    loops: &'a [usize],
    looked_up: &'a [bool],
    /// Whether each source, in the order written, looked up, is kept by its values
    /// (`docs/sql-new-reads-plan.md`, section 6).
    kept: &'a [bool],
    picks: &'a [Option<numbers::OwnRead>],
}

/// The reads of the loops `laid`, and the groups' fills: each conjunct at its place, each
/// later table looked up where `looked_up` says and an index answers a conjunct with an
/// outer column, held otherwise; with `scanned`, every table read by a scan (the reference
/// of the order). A table read over its own conjuncts reads through the index `picks`
/// gives it, the gather's (`docs/sql-counts-plan.md`, section 6). Where `first` is given,
/// the first table is read in its index's order (`docs/sql-ordered-reads-plan.md`,
/// section 4): its access as the pick made it, not put in row id order, or, where the index
/// takes none of its conjuncts, the index read whole, every conjunct at it its filter; and
/// each link of its chain looked up through the link's index, read in its order (section 7).
/// Each conjunct is cloned into its place; no source is.
#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn readings(
    laid: Laid<'_>,
    conjuncts: &[Conjunct],
    sources: &[Source],
    starts: &[usize],
    scanned: bool,
    collations: &crate::model::tables::Collations,
    first: Option<InOrderAt<'_>>,
    new_reads: NewReads,
) -> (Vec<Reading>, Vec<Fill>) {
    let Laid {
        layout,
        loops,
        looked_up,
        kept: kept_lookups,
        picks,
    } = laid;
    let places = places(layout, loops, conjuncts);
    debug_assert!(
        (picks.iter().flatten())
            .filter_map(|p| p.instead.as_ref())
            .all(|m| m.answered.iter().all(|&a| a < conjuncts.len())),
        "a merged read answers the block's conjuncts"
    );
    let mut position = vec![0; loops.len()];
    for (p, &w) in loops.iter().enumerate() {
        position[w] = p;
    }
    let mut reads = Vec::with_capacity(loops.len());
    for (p, &w) in loops.iter().enumerate() {
        let at: Vec<&Conjunct> = (conjuncts.iter().zip(&places))
            .filter(|(_, place)| **place == Place::At(p))
            .map(|(c, _)| c)
            .collect();
        // Each one's place among the block's conjuncts.
        let at_index: Vec<usize> = (0..conjuncts.len())
            .filter(|&i| places[i] == Place::At(p))
            .collect();
        // A conjunct that waits is a joining one, evaluated after those of its table.
        let is_own = |c: &Conjunct| c.waits.is_empty() && c.reads.iter().all(|&r| r == w);
        let start = starts[w];
        let table = match (&sources[w], scanned) {
            (Source::Table(table, _), false) => Some(table),
            _ => None,
        };
        // Whether the conjunct at `i` of `at` is an inferred one that what is applied at this
        // table or before it already implies, as the estimate's two rules have it
        // (`docs/sql-conditions-plan.md`, section 9 and "After the review"): a copy where
        // another of its family is at a table read before, or earlier among `at`, the
        // equality that carries it applied here; an equality that joins this table to those
        // before it where another of its class, earlier among `at`, does. Such a one is in
        // the plan only where a read takes it.
        let implied = |i: usize| {
            let c = at[i];
            if !c.inferred {
                return false;
            }
            if let Some(f) = c.family {
                let before = (conjuncts.iter().zip(&places)).any(|(d, place)| {
                    d.family == Some(f) && matches!(place, Place::At(q) if *q < p)
                });
                return before || at[..i].iter().any(|d| d.family == Some(f));
            }
            match c.class {
                Some(k) if !is_own(c) => (at[..i].iter()).any(|d| d.class == Some(k) && !is_own(d)),
                _ => false,
            }
        };
        // The conjuncts of `list`, places among `at`, that are evaluated: the written ones,
        // and each inferred one nothing implies, so that the rows the estimate counted on
        // it keeping are kept.
        let kept = |list: Vec<usize>| {
            and((list.into_iter())
                .filter(|&i| !implied(i))
                .map(|i| at[i].bound.clone())
                .collect())
        };
        // A read of this table alone over `list`, places among `at`: each conjunct the read
        // does not answer stays in its filter, but the implied ones, put last, which only
        // a read takes.
        let picked = |table: &Table, list: Vec<usize>| {
            // A read of several indexes the gather took (`docs/sql-new-reads-plan.md`,
            // section 11): what its parts answer leaves the filter.
            if let Some(merged) = picks[w].as_ref().and_then(|p| p.instead.as_deref()) {
                let left = (list.into_iter())
                    .filter(|&i| !merged.answered.contains(&at_index[i]))
                    .collect();
                return index::Picked {
                    access: merged.access.clone(),
                    filter: kept(left),
                    fixed: Vec::new(),
                    reach: index::Reach::default(),
                    read: estimate::Read::NONE,
                    order: index::Order::Held,
                };
            }
            let (stay, rest): (Vec<usize>, Vec<usize>) =
                list.into_iter().partition(|&i| !implied(i));
            let count = stay.len();
            let list: Vec<Bound> = (stay.into_iter().chain(rest))
                .map(|i| at[i].bound.clone())
                .collect();
            let take = picks[w].as_ref().map(|p| p.index.as_str());
            index::pick_at(table, start, collations, list, count, take)
        };
        let all = || (0..at.len()).collect::<Vec<usize>>();
        let read = if p == 0 {
            match (table, first.map(|f| (f.index, f.ids))) {
                (Some(table), Some((x, ids))) => {
                    let picked = (!at.is_empty()).then(|| picked(table, all()));
                    match picked {
                        Some(index::Picked {
                            access:
                                Access::Index {
                                    index,
                                    ranges,
                                    then,
                                    ..
                                },
                            filter,
                            ..
                        }) if index == x => Reading::Held {
                            access: Access::Index {
                                index,
                                ranges,
                                ids,
                                then,
                                carry: false,
                            },
                            filter,
                            joining: None,
                            keyed: None,
                        },
                        // A made read, read in its own index's order
                        // (`docs/sql-ordered-reads-plan.md`, section 9).
                        Some(index::Picked {
                            access: Access::Made { index, values, .. },
                            filter,
                            ..
                        }) if index == x => Reading::Held {
                            access: Access::Made {
                                index,
                                values,
                                ids,
                                budget: None,
                                carry: false,
                            },
                            filter,
                            joining: None,
                            keyed: None,
                        },
                        _ => Reading::Held {
                            access: Access::index(x.to_string(), vec![whole_range()], ids),
                            filter: kept(all()),
                            joining: None,
                            keyed: None,
                        },
                    }
                }
                (Some(table), None) if !at.is_empty() => {
                    let picked = picked(table, all());
                    Reading::Held {
                        access: group::in_row_id_order(picked.access),
                        filter: picked.filter,
                        joining: None,
                        keyed: None,
                    }
                }
                _ => Reading::Held {
                    access: Access::Scan,
                    filter: kept(all()),
                    joining: None,
                    keyed: None,
                },
            }
        } else {
            let bounds: Vec<&Bound> = at.iter().map(|c| &c.bound).collect();
            // A link of a chain, looked up through its index in that index's order.
            let link = first.and_then(|f| f.chain.iter().find(|link| link.source == w));
            let take = link.map(|link| link.index.as_str());
            let looked = match table {
                Some(table) if looked_up[w] => {
                    index::look_up(table, start, collations, &bounds, take, new_reads.values)
                        .filter(|l| l.outer)
                }
                _ => None,
            };
            debug_assert!(
                link.is_none()
                    || looked
                        .as_ref()
                        .is_some_and(|l| Some(l.index.as_str()) == take),
                "a chain's link is looked up through its index"
            );
            let of = |own: bool| -> Vec<usize> {
                (0..at.len()).filter(|&i| is_own(at[i]) == own).collect()
            };
            match looked {
                Some(looked) => {
                    let left = |own: bool| {
                        let mut list = of(own);
                        list.retain(|i| !looked.answered.contains(i));
                        list
                    };
                    let ids = match link {
                        Some(link) if link.index == looked.index => in_order_ids(link.descending),
                        _ => Ids::Sorted,
                    };
                    // A value known from the outer row put in (`docs/sql-new-reads-plan.md`,
                    // section 5): its expression, where its conjunct leaves the filter, else
                    // its place among the joining conjuncts evaluated, which it stays in.
                    let joining: Vec<usize> =
                        (left(false).into_iter()).filter(|&i| !implied(i)).collect();
                    let mut values = looked.templates;
                    for template in &mut values {
                        let (index::Form::Value {
                            value: index::Operand::Known(known),
                            ..
                        }
                        | index::Form::Stem {
                            pattern: index::Operand::Known(known),
                            ..
                        }) = &mut template.form
                        else {
                            continue;
                        };
                        let index::Known::Pending(i, side) = **known else {
                            continue;
                        };
                        **known = match joining.iter().position(|&j| j == i) {
                            Some(k) => index::Known::Joining(k, side),
                            None => index::Known::Own(Box::new(side.of(&at[i].bound).clone())),
                        };
                    }
                    Reading::Lookup {
                        filter: kept(left(true)),
                        joining: kept(joining),
                        index: looked.index,
                        values,
                        ids,
                        // Kept by its values, and its last key kept, but for a chain's link,
                        // read as the loops ask, and a lookup of a set
                        // (`docs/sql-new-reads-plan.md`, section 6).
                        looking: {
                            let keeps = new_reads.kept && link.is_none() && !looked.set;
                            Looking {
                                scan_held: new_reads.hold_scan,
                                kept: keeps && kept_lookups[w],
                                last: keeps,
                                batch: false,
                            }
                        },
                    }
                }
                None => {
                    let own = of(true);
                    // The joining conjuncts evaluated, the key's equalities among them
                    // (`docs/sql-new-reads-plan.md`, section 4): never under the reference.
                    let joining_list: Vec<usize> =
                        (of(false).into_iter()).filter(|&i| !implied(i)).collect();
                    let width = sources[w].width();
                    let parts: Vec<KeyPart> = match new_reads.keyed && !scanned {
                        true => (joining_list.iter().enumerate())
                            .filter(|(_, i)| at[**i].waits.is_empty())
                            .filter_map(|(k, &i)| {
                                let (column, value_left, collation) = key_part(
                                    &at[i].bound,
                                    start,
                                    width,
                                    collations,
                                    new_reads.values,
                                )?;
                                Some(KeyPart {
                                    column,
                                    conjunct: k,
                                    value_left,
                                    collation,
                                })
                            })
                            .collect(),
                        false => Vec::new(),
                    };
                    let keyed = (!parts.is_empty()).then(|| Box::new(Keyed { parts }));
                    let joining = and((joining_list.into_iter())
                        .map(|i| at[i].bound.clone())
                        .collect());
                    let (access, filter) = match table {
                        Some(table) if !own.is_empty() => {
                            let picked = picked(table, own);
                            (group::in_row_id_order(picked.access), picked.filter)
                        }
                        _ => (Access::Scan, kept(own)),
                    };
                    Reading::Held {
                        access,
                        filter,
                        joining,
                        keyed,
                    }
                }
            }
        };
        reads.push(read);
    }
    let fills = (layout.groups.iter().enumerate())
        .map(|(g, group)| {
            let at = group.members.iter().map(|&m| position[m]);
            let of = |want: Place| {
                and((conjuncts.iter().zip(&places))
                    .filter(|(c, place)| **place == want && !c.inferred)
                    .map(|(c, _)| c.bound.clone())
                    .collect())
            };
            Fill {
                first: at.clone().min().expect("a group has a table"),
                last: at.max().expect("a group has a table"),
                before: of(Place::Before(g)),
                after: of(Place::Waits(g)),
            }
        })
        .collect();
    (reads, fills)
}

/// Whether `bound`, a joining conjunct at the later table whose columns, `width` of them,
/// start at `start` in the joined row, is an equality of a held table's key
/// (`docs/sql-new-reads-plan.md`, section 4): `column = value`, the column a bare one of the
/// table, the value reading none of its columns (with `values`, any such expression, a
/// correlated scalar subquery among them, section 5; without, a bare column of a table
/// before it), compared as an index orders them in one type, TEXT in a collation the handle
/// has. Its column's place among the table's columns, whether the value is the left operand,
/// and the collation.
pub(in crate::sql) fn key_part(
    bound: &Bound,
    start: usize,
    width: usize,
    collations: &crate::model::tables::Collations,
    values: bool,
) -> Option<(usize, bool, Option<String>)> {
    let Bound::Compare {
        op: crate::sql::expr::CompareOp::Eq,
        left,
        right,
        by: crate::sql::expr::By::Index(collation),
        ..
    } = bound
    else {
        return None;
    };
    if collation
        .as_deref()
        .is_some_and(|c| !collations.contains(c))
    {
        return None;
    }
    let held = |p: usize| (start..start + width).contains(&p);
    let own = |b: &Bound| match b {
        Bound::Column(p) if held(*p) => Some(*p - start),
        _ => None,
    };
    let value = |b: &Bound| match b {
        Bound::Column(p) => !held(*p),
        _ => values && !b.columns().into_iter().any(held),
    };
    match (own(left), own(right)) {
        (Some(c), None) if value(right) => Some((c, false, collation.clone())),
        (None, Some(c)) if value(left) => Some((c, true, collation.clone())),
        _ => None,
    }
}

/// One range of an index, unbounded at both ends: the index read whole.
fn whole_range() -> Range {
    Range {
        from: std::ops::Bound::Unbounded,
        to: std::ops::Bound::Unbounded,
    }
}
