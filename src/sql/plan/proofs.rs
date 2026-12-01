//! The pass's rules (`docs/sql-proofs-plan.md`): work a block's rows do not need, proved
//! away before its reads are chosen, from what is known of its rows (`known.rs`). Each
//! rule edits a [`Block`] in place, and the plan it becomes is of a shape the planner
//! makes today; none runs where [`Choices::proofs`] is false, in the reference and under
//! `Rewrites::Conditions`.
//!
//! **The order** (section 3): `LEFT` joins dropped (section 12); outer joins made inner
//! (13); aggregates merged (6); subqueries the same given one number (10); a `DISTINCT`
//! proved away (7); sort keys dropped (8); and where a key went, `LEFT` joins dropped once
//! more, since a key may have been all that read a table. The joins go first, since the
//! facts the others read are of the block as it then is; a `DISTINCT` before the sort
//! keys, since a `DISTINCT`'s rows come in an order of their own.
//!
//! Every rule is a loop over lists of its own, and a function of its own, not inlined, so
//! that the pass's frame, under every level of subqueries, holds little (section 18).

use std::cmp::Ordering;

use super::block::{Block, Blocks, Compound};
use super::join::{Joined, Layout};
use super::known::{self, Scope};
use super::{Choices, Key, LoopOrder, conditions};
use crate::model::tables::{Collations, Value};
use crate::sql::exec::note::{self, Rule};
use crate::sql::expr::aggregate::Aggregate;
use crate::sql::expr::{Bound, By, Capture, CompareOp, HeldMut, RowForm, Subquery};

/// The pass's rules over `block`, in the order of section 3, where `choices` says.
pub(super) fn pass(choices: &Choices, block: &mut Block) {
    if !choices.proofs() {
        return;
    }
    dropped(choices, block);
    inner(choices, block);
    merged(block);
    shared(block);
    distinct(block);
    if keys(block, choices.in_order().groups) {
        dropped(choices, block);
    }
}

/// The width of `block`'s row: its sources' columns side by side.
fn width(block: &Block) -> usize {
    match (block.starts.last(), block.sources.last()) {
        (Some(start), Some(source)) => start + source.width(),
        _ => 0,
    }
}

/// Whether two aggregates are one (section 6): the same function, `DISTINCT` inside and
/// collation, and arguments alike, or both `count(*)`.
fn one_aggregate(a: &Aggregate, b: &Aggregate) -> bool {
    a.function == b.function
        && a.distinct == b.distinct
        && a.collation == b.collation
        && match (&a.arg, &b.arg) {
            (None, None) => true,
            (Some(x), Some(y)) => x.alike(y),
            _ => false,
        }
}

/// An aggregate written twice (section 6): the second and later of the aggregates that
/// are one go from the grouping, and every position after the row's columns in the
/// items, the `HAVING` and the sort keys is moved to the one kept. The row a group shows
/// was settled by the binder from the aggregates as written, and keeps its answer, its
/// place moved: `min(a), min(a), name` computes one `min` and still shows each group's
/// first row.
#[inline(never)]
fn merged(block: &mut Block) {
    let width = width(block);
    let Some(group) = &mut block.group else {
        return;
    };
    let n = group.aggregates.len();
    // The place each aggregate's result is kept at, among those kept.
    let mut place: Vec<usize> = Vec::with_capacity(n);
    let mut kept: Vec<usize> = Vec::new();
    for j in 0..n {
        let a = &group.aggregates[j];
        match (kept.iter()).position(|&k| one_aggregate(&group.aggregates[k], a)) {
            Some(i) => place.push(i),
            None => {
                place.push(kept.len());
                kept.push(j);
            }
        }
    }
    if kept.len() == n {
        return;
    }
    note::fired(Rule::Merged);
    let mut j = 0;
    group.aggregates.retain(|_| {
        let keep = kept.contains(&j);
        j += 1;
        keep
    });
    group.shown = group.shown.map(|s| place[s]);
    let moved = |p: usize| match p.checked_sub(width) {
        Some(a) => width + place[a],
        None => p,
    };
    if let Some(having) = &mut group.having {
        having.moved(&moved, None);
    }
    for output in &mut block.output {
        output.value.moved(&moved, None);
    }
    for key in &mut block.order {
        key.value.moved(&moved, None);
    }
}

/// A `DISTINCT` proved away (section 7), where the block's result rows differ already:
/// with no grouping, where its items that are bare columns, each in the collation the
/// `DISTINCT` compares it by, are a key of its rows (one row at most is a key of none);
/// with a `GROUP BY`, where every key is a bare column and an item compared by the
/// `DISTINCT` in the key's collation; with a grouping of no `GROUP BY`, always, since it
/// gives one row. The block is then a plain query, and its rows come as one's. Not where
/// the block is `ordered`: the order its rows come in reaches a value of what holds it,
/// and the rows of a plain query come in another (the review).
#[inline(never)]
fn distinct(block: &mut Block) {
    let Some(by) = &block.distinct else {
        return;
    };
    if block.ordered {
        return;
    }
    let width = width(block);
    let bare = |value: &Bound| match value {
        Bound::Column(p) if *p < width => Some(*p),
        _ => None,
    };
    let proved = match &block.group {
        None => {
            let set: Vec<(usize, Option<String>)> = (block.output.iter().zip(by))
                .filter_map(|(o, c)| Some((bare(&o.value)?, c.clone())))
                .collect();
            Scope::of(block).key(&set)
        }
        Some(group) if group.keys.is_empty() => true,
        Some(group) => group.keys.iter().all(|k| {
            bare(&k.value).is_some_and(|p| {
                (block.output.iter().zip(by))
                    .any(|(o, c)| o.value == Bound::Column(p) && *c == k.collation)
            })
        }),
    };
    if proved {
        note::fired(Rule::Distinct);
        block.distinct = None;
    }
}

/// Sort keys that order nothing (section 8), in this order: every key where one row at
/// most reaches the tail, or a grouping has no `GROUP BY`; a key that is a bare column
/// fixed in its collation; a key alike an earlier key in its collation, or a bare column
/// of the class of an earlier key's column, in the class's collation; every key past
/// those that are a key of the block's rows (bare columns each in its column's own
/// collation), or under a grouping past those alike every key of its `GROUP BY`; and every
/// key left where, in order and ascending, they are alike the first keys of the `GROUP
/// BY` (a constant key passed over) and the block is no `SELECT DISTINCT`, or alike a
/// `SELECT DISTINCT`'s first items in its collations: the rows come sorted. The first four
/// drop keys by which no two rows differ, so a stable sort gives the sequence it gave.
///
/// A block of one source whose keys all went, which neither groups nor is a `SELECT
/// DISTINCT`, is marked to read in row id order: the order the sort read its rows in and
/// left its ties in. Where `backward`, keys left that are every key of the `GROUP BY` (a
/// constant passed over), in order and all descending, are dropped too, and the groups
/// given last to first (`Group::backward`, `docs/sql-ordered-reads-plan.md`, section 12):
/// the groups differ in their keys, so it is the sort's sequence. Whether a key went.
#[inline(never)]
fn keys(block: &mut Block, backward: bool) -> bool {
    if block.order.is_empty() {
        return false;
    }
    let width = width(block);
    let scope = Scope::of(block);
    let row = scope.row();
    let bare = |value: &Bound| match value {
        Bound::Column(p) if *p < width => Some(*p),
        _ => None,
    };
    let group = block.group.as_ref();
    let order = &block.order;
    // The places of the keys kept: a key is never cloned, its value as tall as an
    // expression bound twice.
    let mut kept: Vec<usize> = Vec::new();
    let mut reversed = false;
    if !row.single && !group.is_some_and(|g| g.keys.is_empty()) {
        for (i, key) in order.iter().enumerate() {
            let p = bare(&key.value);
            let fixed = p.is_some_and(|p| row.fixed.contains(&(p, key.collation.clone())));
            let again = (kept.iter().map(|&k| &order[k]))
                .any(|k| k.collation == key.collation && k.value.alike(&key.value))
                || p.is_some_and(|p| {
                    (kept.iter().map(|&k| &order[k])).any(|k| {
                        let Some(q) = bare(&k.value) else {
                            return false;
                        };
                        k.collation == key.collation
                            && (row.classes.iter()).any(|(c, members)| {
                                *c == key.collation && members.contains(&p) && members.contains(&q)
                            })
                    })
                });
            if fixed || again {
                continue;
            }
            kept.push(i);
            let past = match group {
                None => {
                    let set: Vec<(usize, Option<String>)> = (kept.iter().map(|&k| &order[k]))
                        .filter_map(|k| Some((bare(&k.value)?, k.collation.clone())))
                        .collect();
                    scope.key(&set)
                }
                Some(g) => (g.keys.iter()).all(|gk| {
                    (kept.iter().map(|&k| &order[k]))
                        .any(|k| k.collation == gk.collation && k.value.alike(&gk.value))
                }),
            };
            if past {
                break;
            }
        }
        let left = || kept.iter().map(|&k| &order[k]);
        let ascending = left().all(|k| !k.descending);
        let sorted = match (&block.distinct, group) {
            (Some(by), _) => {
                kept.len() <= block.output.len()
                    && (left().zip(block.output.iter().zip(by)))
                        .all(|(k, (o, c))| *c == k.collation && k.value.alike(&o.value))
            }
            (None, Some(g)) if !g.keys.is_empty() => {
                let firsts: Vec<&Key> = g.keys.iter().filter(|k| !k.value.is_const()).collect();
                kept.len() <= firsts.len()
                    && (left().zip(firsts))
                        .all(|(k, g)| k.collation == g.collation && k.value.alike(&g.value))
            }
            _ => false,
        };
        // Every key of the `GROUP BY`, all descending: the groups read backwards.
        let descending = left().all(|k| k.descending);
        let every = match (&block.distinct, group) {
            (None, Some(g)) if backward && descending && !kept.is_empty() => {
                let firsts: Vec<&Key> = g.keys.iter().filter(|k| !k.value.is_const()).collect();
                kept.len() == firsts.len()
                    && (left().zip(firsts))
                        .all(|(k, g)| k.collation == g.collation && k.value.alike(&g.value))
            }
            _ => false,
        };
        if ascending && sorted {
            kept.clear();
        } else if every {
            kept.clear();
            reversed = true;
        }
    }
    if kept.len() == order.len() {
        return false;
    }
    note::fired(Rule::Keys);
    drop(scope);
    if reversed && let Some(group) = &mut block.group {
        group.backward = true;
    }
    let mut i = 0;
    block.order.retain(|_| {
        let keep = kept.contains(&i);
        i += 1;
        keep
    });
    if block.order.is_empty()
        && block.sources.len() == 1
        && block.group.is_none()
        && block.distinct.is_none()
    {
        block.by_row_id = true;
    }
    true
}

/// What a subquery stands in (section 9): what its rows are read for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Holder {
    /// `EXISTS`: whether a row comes.
    Exists,
    /// `IN`, `NOT IN`, `ANY` or `ALL`, of a value or of a row: a set, its least and its
    /// greatest.
    Set,
    /// A scalar subquery: its one row.
    Scalar,
    /// `FROM`, where the block around it has several sources or sort keys of its own,
    /// neither groups nor is a `SELECT DISTINCT`, and is not `ordered` (assumption 4), and
    /// so reads its rows in no order of theirs.
    From,
    /// `FROM`, where the block around it groups, is a `SELECT DISTINCT` or is `ordered`
    /// itself: the order of its rows reaches a value (a group's shown row, a REAL `sum`,
    /// the row a `DISTINCT` or a plain `UNION` keeps), through the block around or through
    /// a sort of it that leaves its ties in their order. Nothing is left out, and its
    /// blocks are marked `ordered` (the review).
    Ordered,
    /// Anything else: a column of a row subquery, or a subquery in `FROM` the block around
    /// reads alone and in its order, which is then a sequence alone.
    Kept,
}

/// What `bound`, which holds a subquery, holds it as.
pub(super) fn holder_of(bound: &Bound) -> Holder {
    match bound {
        Bound::Exists(_) => Holder::Exists,
        Bound::InSubquery { .. } | Bound::Quantified { .. } => Holder::Set,
        Bound::Scalar(_) => Holder::Scalar,
        Bound::Row(form) => match **form {
            RowForm::InSubquery { .. } | RowForm::Quantified { .. } => Holder::Set,
            _ => Holder::Kept,
        },
        _ => Holder::Kept,
    }
}

/// What a subquery's holder does not read, left out of its blocks before they are read
/// (section 9): under `EXISTS` with no window, or an offset of 0, its sort keys, its
/// `DISTINCT` and a compound's plain `UNION`s (its arms' `DISTINCT`s with them); under
/// `EXISTS` with an offset, its sort keys alone; under `IN`, `ANY` and `ALL` with no
/// window, its sort keys, its `DISTINCT` and the plain `UNION`s; a scalar subquery's sort
/// keys, with no window; and one in `FROM` the block around reads in no order, its sort
/// keys, with no window. Whether a row exists does not rest on the rows' order nor on
/// which are equal, and with an offset it rests on their count; a set, a least and a
/// greatest are the same of rows given twice; a scalar subquery of two rows is an error
/// whatever their order. Under [`Holder::Ordered`] nothing goes, and the block, or each
/// arm of the compound, is marked `ordered`.
pub(super) fn unread(blocks: &mut Blocks, holder: Holder) {
    if holder == Holder::Ordered {
        match blocks {
            Blocks::One(block) => block.ordered = true,
            Blocks::Compound(compound) => {
                compound.arms.iter_mut().for_each(|arm| arm.ordered = true);
            }
        }
        return;
    }
    let window = match blocks {
        Blocks::One(block) => block.window,
        Blocks::Compound(compound) => compound.window,
    };
    let (keys, equal) = match (holder, window) {
        (Holder::Exists, None) => (true, true),
        (Holder::Exists, Some(w)) => (true, w.offset == 0),
        (Holder::Set, None) => (true, true),
        (Holder::Scalar | Holder::From, None) => (true, false),
        _ => (false, false),
    };
    let mut changed = false;
    match blocks {
        Blocks::One(block) => {
            changed |= keys && !block.order.is_empty();
            if keys {
                block.order.clear();
            }
            changed |= equal && block.distinct.is_some();
            if equal {
                block.distinct = None;
            }
        }
        Blocks::Compound(compound) => {
            changed |= keys && !compound.order.is_empty();
            if keys {
                compound.order.clear();
            }
            if equal {
                changed |= compound.once > 0;
                compound.once = 0;
                compound.by.clear();
                for arm in &mut compound.arms {
                    changed |= arm.distinct.is_some();
                    arm.distinct = None;
                }
            }
        }
    }
    if changed {
        note::fired(Rule::Holder);
    }
}

/// The kind of a subquery's holder that the executor keeps its result by
/// (`exec/subquery.rs`): two subqueries share a number only in one kind, with one `By`.
#[derive(Debug, Clone, PartialEq)]
enum Kind {
    Scalar,
    Exists,
    In(By),
    Quantified(CompareOp, bool, By),
    RowIn(Vec<By>),
    RowQuantified(CompareOp, bool, Vec<By>),
}

fn kind_of(bound: &Bound) -> Option<Kind> {
    Some(match bound {
        Bound::Scalar(_) => Kind::Scalar,
        Bound::Exists(_) => Kind::Exists,
        Bound::InSubquery { by, .. } => Kind::In(by.clone()),
        Bound::Quantified { rest, .. } => Kind::Quantified(rest.op, rest.all, rest.by.clone()),
        Bound::Row(form) => match &**form {
            RowForm::InSubquery { by, .. } => Kind::RowIn(by.clone()),
            RowForm::Quantified { op, all, by, .. } => Kind::RowQuantified(*op, *all, by.clone()),
            _ => return None,
        },
        _ => return None,
    })
}

/// A subquery written twice (section 10): among the subqueries the block's expressions
/// hold (the roots `finish` walks), two that are uncorrelated, of one kind and `By`, and
/// alike, given the lower number. They are then copies as an alias's are: the read half
/// reads the first of a number and gives the others its plan, and the executor keeps an
/// uncorrelated subquery's result by its number, so it runs once.
#[inline(never)]
fn shared(block: &mut Block) {
    let Block {
        conjuncts,
        output,
        group,
        order,
        ..
    } = block;
    let mut stack: Vec<&mut Bound> = Vec::new();
    stack.extend(output.iter_mut().map(|o| &mut o.value));
    stack.extend(conjuncts.iter_mut().map(|c| &mut c.bound));
    if let Some(group) = group {
        stack.extend(group.keys.iter_mut().map(|k| &mut k.value));
        stack.extend(group.aggregates.iter_mut().filter_map(|a| a.arg.as_mut()));
        stack.extend(group.having.as_mut());
    }
    stack.extend(order.iter_mut().map(|k| &mut k.value));
    let mut found: Vec<(Kind, &mut Subquery)> = Vec::new();
    while let Some(bound) = stack.pop() {
        let kind = kind_of(bound);
        let Some(HeldMut::Subquery(subquery)) = bound.parts_mut(&mut stack) else {
            continue;
        };
        if !subquery.captures.is_empty() {
            stack.extend(subquery.captures.iter_mut().filter_map(|c| match c {
                Capture::Alias(value) => Some(value),
                _ => None,
            }));
        } else if let Some(kind) = kind
            && subquery.bound.is_some()
        {
            found.push((kind, subquery));
        }
    }
    found.sort_by_key(|(_, s)| s.id);
    let mut any = false;
    for i in 0..found.len() {
        let same = (0..i).find(|&j| {
            let (a, b) = (&found[j], &found[i]);
            a.1.id != b.1.id
                && a.0 == b.0
                && match (&a.1.bound, &b.1.bound) {
                    (Some(x), Some(y)) => x.alike(y),
                    _ => false,
                }
        });
        if let Some(j) = same {
            found[i].1.id = found[j].1.id;
            any = true;
        }
    }
    if any {
        note::fired(Rule::Shared);
    }
}

/// A `UNION` proved a `UNION ALL` (section 11), in a compound's pass before its arms are
/// read: counting back from the last arm given once, an arm leaves the set where its own
/// rows differ (its facts have a unique set compared by the compound's collations, or it
/// gives one row at most) and it shares no row with any arm before it (for each, some
/// result column in which the two cannot be equal). `once` is lowered past each such arm,
/// and stops at the first that fails; at 0, `by` is emptied. The rows and their sequence
/// are those of today: the first met of equal rows was the one given, and no two are
/// equal.
#[inline(never)]
pub(super) fn compound(choices: &Choices, compound: &mut Compound, collations: &Collations) {
    if !choices.proofs() || compound.once == 0 {
        return;
    }
    let by = &compound.by;
    let mut once = compound.once;
    while once > 0 {
        let a = once - 1;
        let arm = &compound.arms[a];
        if !own(arm, by) {
            break;
        }
        let apart = (0..a).all(|b| {
            (0..by.len()).any(|c| {
                let cmp = |x: &Value, y: &Value| collations.compare(by[c].as_deref(), x, y);
                let x = values(arm, c, &by[c], &cmp);
                let y = values(&compound.arms[b], c, &by[c], &cmp);
                !x.meets(&y, &cmp)
            })
        });
        if !apart {
            break;
        }
        once -= 1;
    }
    if once == compound.once {
        return;
    }
    note::fired(Rule::UnionAll);
    compound.once = once;
    if once == 0 {
        compound.by.clear();
    }
}

/// Whether `arm`'s own rows differ in the collations `by` (section 11): its facts have a
/// unique set compared by them, or it gives one row at most.
fn own(arm: &Block, by: &[Option<String>]) -> bool {
    let known = known::of_block(arm);
    known.one_row
        || (known.unique.iter())
            .any(|set| (set.iter()).all(|(c, collation)| by.get(*c) == Some(collation)))
}

/// Marks `ordered` each arm given once of `compound` whose own rows it does not prove to
/// differ in the compound's collations (the review): of two of its rows equal in them, the
/// first met is the one kept, so the order its rows come in reaches a value. Then its
/// `DISTINCT` stays, and a sort of a subquery in its `FROM`. After [`compound`], on the
/// `once` it leaves; an arm of a compound that is `ordered` itself was marked by
/// [`unread`].
#[inline(never)]
pub(super) fn ordered_arms(choices: &Choices, compound: &mut Compound) {
    if !choices.proofs() {
        return;
    }
    let Compound { arms, once, by, .. } = compound;
    for arm in arms.iter_mut().take(*once) {
        if !arm.ordered && !own(arm, by) {
            arm.ordered = true;
        }
    }
}

/// How two values compare in one collation: `None` where they do not.
type Cmp<'a> = dyn Fn(&Value, &Value) -> Option<Ordering> + 'a;

/// The values an arm's result column can hold (section 11): every value, NULL among them;
/// or none but NULL, the points it is held to, where it is, and within the bounds, each
/// with whether it is included.
#[derive(Debug, Default)]
struct Values {
    all: bool,
    points: Option<Vec<Value>>,
    low: Option<(Value, bool)>,
    high: Option<(Value, bool)>,
}

impl Values {
    /// Held to the points of `list` too.
    fn among(&mut self, list: Vec<Value>, cmp: &Cmp<'_>) {
        self.points = Some(match self.points.take() {
            None => list,
            Some(points) => (points.into_iter())
                .filter(|v| list.iter().any(|w| cmp(v, w) == Some(Ordering::Equal)))
                .collect(),
        });
    }

    /// Held above `k`, or at it where `included`, too.
    fn above(&mut self, k: Value, included: bool, cmp: &Cmp<'_>) {
        let tighter = match &self.low {
            None => true,
            Some((l, li)) => match cmp(&k, l) {
                Some(Ordering::Greater) => true,
                Some(Ordering::Equal) => *li && !included,
                _ => false,
            },
        };
        if tighter {
            self.low = Some((k, included));
        }
    }

    /// Held below `k`, or at it where `included`, too.
    fn below(&mut self, k: Value, included: bool, cmp: &Cmp<'_>) {
        let tighter = match &self.high {
            None => true,
            Some((h, hi)) => match cmp(&k, h) {
                Some(Ordering::Less) => true,
                Some(Ordering::Equal) => *hi && !included,
                _ => false,
            },
        };
        if tighter {
            self.high = Some((k, included));
        }
    }

    /// Whether `v` is within the bounds; values that do not compare are taken to be.
    fn within(&self, v: &Value, cmp: &Cmp<'_>) -> bool {
        let low = self
            .low
            .as_ref()
            .is_none_or(|(l, included)| match cmp(v, l) {
                Some(Ordering::Greater) | None => true,
                Some(Ordering::Equal) => *included,
                Some(Ordering::Less) => false,
            });
        let high = self
            .high
            .as_ref()
            .is_none_or(|(h, included)| match cmp(v, h) {
                Some(Ordering::Less) | None => true,
                Some(Ordering::Equal) => *included,
                Some(Ordering::Greater) => false,
            });
        low && high
    }

    /// Whether a value of these can be equal to one of `other`'s; values that do not
    /// compare are taken to.
    fn meets(&self, other: &Values, cmp: &Cmp<'_>) -> bool {
        if self.all || other.all {
            return true;
        }
        let both = |v: &Value| self.within(v, cmp) && other.within(v, cmp);
        match (&self.points, &other.points) {
            (Some(a), Some(b)) => a.iter().any(|x| {
                both(x)
                    && b.iter()
                        .any(|y| cmp(x, y).is_none_or(|o| o == Ordering::Equal))
            }),
            (Some(points), None) | (None, Some(points)) => points.iter().any(both),
            (None, None) => {
                // The greater low against the lesser high.
                let mut meet = Values::default();
                for (bound, included) in [&self.low, &other.low].into_iter().flatten() {
                    meet.above(bound.clone(), *included, cmp);
                }
                for (bound, included) in [&self.high, &other.high].into_iter().flatten() {
                    meet.below(bound.clone(), *included, cmp);
                }
                match (&meet.low, &meet.high) {
                    (Some((l, li)), Some((h, hi))) => match cmp(l, h) {
                        Some(Ordering::Less) | None => true,
                        Some(Ordering::Equal) => *li && *hi,
                        Some(Ordering::Greater) => false,
                    },
                    _ => true,
                }
            }
        }
    }
}

/// What `arm`'s result column `c` can hold, compared in `collation` (section 11): a
/// constant that is not NULL, a point; a bare column of the row, with the conditions of
/// constants of the block's scope on it (`=`, `<`, `<=`, `>`, `>=`, `BETWEEN` and `IN` of
/// constants, each compared in `collation`), the points and bounds they hold it to; any
/// other, every value.
fn values(arm: &Block, c: usize, collation: &Option<String>, cmp: &Cmp<'_>) -> Values {
    let every = Values {
        all: true,
        ..Values::default()
    };
    let width = width(arm);
    let value = &arm.output[c].value;
    match value {
        Bound::Const(Value::Null) => return every,
        Bound::Const(v) => {
            return Values {
                points: Some(vec![v.clone()]),
                ..Values::default()
            };
        }
        Bound::Column(p) if *p < width => {}
        _ => return every,
    }
    // A grouping of no `GROUP BY` shows a row of NULLs over no row.
    if arm.group.as_ref().is_some_and(|g| g.keys.is_empty()) {
        return every;
    }
    let layout = Layout::of(&arm.joined);
    let in_collation = |by: &By| matches!(by, By::Index(b) if b == collation);
    let constant = |b: &Bound| match b {
        Bound::Const(v) if *v != Value::Null => Some(v.clone()),
        _ => None,
    };
    let mut out = Values::default();
    let mut held = false;
    for conjunct in &arm.conjuncts {
        if !layout.inside(conjunct.on).is_empty() {
            continue;
        }
        match &conjunct.bound {
            Bound::Compare {
                op,
                left,
                right,
                by,
                ..
            } if *op != CompareOp::NotEq && in_collation(by) => {
                let (op, k) = if **left == *value {
                    (*op, constant(right))
                } else if **right == *value {
                    (op.mirrored(), constant(left))
                } else {
                    continue;
                };
                let Some(k) = k else {
                    continue;
                };
                held = true;
                match op {
                    CompareOp::Eq => out.among(vec![k], cmp),
                    CompareOp::Lt => out.below(k, false, cmp),
                    CompareOp::LtEq => out.below(k, true, cmp),
                    CompareOp::Gt => out.above(k, false, cmp),
                    CompareOp::GtEq => out.above(k, true, cmp),
                    CompareOp::NotEq => unreachable!("left out above"),
                }
            }
            Bound::Between {
                operand,
                low,
                high,
                negated: false,
                by,
                ..
            } if **operand == *value && by.iter().all(in_collation) => {
                let (Some(l), Some(h)) = (constant(low), constant(high)) else {
                    continue;
                };
                held = true;
                out.above(l, true, cmp);
                out.below(h, true, cmp);
            }
            Bound::In {
                operand,
                list,
                negated: false,
                ..
            } if **operand == *value
                && !list.is_empty()
                && list.iter().all(|(k, by)| k.is_const() && in_collation(by)) =>
            {
                held = true;
                out.among(list.iter().filter_map(|(k, _)| constant(k)).collect(), cmp);
            }
            _ => {}
        }
    }
    if held { out } else { every }
}

// Outer joins (sections 12 and 13).

/// The `LEFT` joins whose table gives nothing, dropped (section 12), until none is: a
/// source joined by `LEFT JOIN`, a member of no group but its own, that nothing reads (no
/// column of it read by an item, a conjunct of the `WHERE` or of another source's `ON`, a
/// key of the grouping, an aggregate's argument, the `HAVING` or a sort key, a
/// subquery's captures among them), and that its `ON` alone pins: a unique set of it has
/// each column held by a conjunct `c = e` of that `ON`, in the set's collation, `e`
/// reading no column of it. Then each row of the rest has exactly one joined row, with the
/// table's row or its NULLs, and nothing looks at which. Not under a test's order or
/// lengths, which name the sources as written. A block left with one source and no sort
/// keys, which neither groups nor is a `SELECT DISTINCT`, reads in row id order, as its
/// first table's scan gave the join's rows. Whether one went.
#[inline(never)]
fn dropped(choices: &Choices, block: &mut Block) -> bool {
    if matches!(choices.order, LoopOrder::Given(_)) || choices.lengths.is_some() {
        return false;
    }
    let mut any = false;
    while let Some(t) = droppable(block) {
        drop_source(block, t);
        any = true;
    }
    if any {
        note::fired(Rule::Dropped);
        if block.sources.len() == 1
            && block.order.is_empty()
            && block.group.is_none()
            && block.distinct.is_none()
        {
            block.by_row_id = true;
        }
    }
    any
}

/// The first source of `block` section 12 drops, if one is.
fn droppable(block: &Block) -> Option<usize> {
    if !block.joined.contains(&Joined::Left) {
        return None;
    }
    let layout = Layout::of(&block.joined);
    let scope = Scope::of(block);
    (1..block.sources.len()).find(|&t| {
        if block.joined[t] != Joined::Left
            || (layout.groups.iter())
                .filter(|g| g.members.contains(&t))
                .count()
                != 1
        {
            return false;
        }
        let (start, end) = (block.starts[t], block.starts[t] + block.sources[t].width());
        let of_t = |p: usize| (start..end).contains(&p);
        let reads_t = |b: &Bound| b.columns().into_iter().any(of_t);
        let group = block.group.as_ref();
        let read = (block.output.iter()).any(|o| reads_t(&o.value))
            || (block.conjuncts.iter()).any(|c| c.on != Some(t) && reads_t(&c.bound))
            || (block.order.iter()).any(|k| reads_t(&k.value))
            || group.is_some_and(|g| {
                (g.keys.iter()).any(|k| reads_t(&k.value))
                    || (g.aggregates.iter()).any(|a| a.arg.as_ref().is_some_and(reads_t))
                    || g.having.as_ref().is_some_and(reads_t)
            });
        if read {
            return false;
        }
        let held = |p: usize, collation: &Option<String>| {
            (block.conjuncts.iter()).any(|c| {
                c.on == Some(t)
                    && (known::column_equals(&c.bound).into_iter()).any(|(q, by, e)| {
                        q == p && by == collation && !e.columns().into_iter().any(of_t)
                    })
            })
        };
        (scope.sets(t).iter()).any(|set| set.iter().all(|(p, c)| held(*p, c)))
    })
}

/// `block` with its source at `t` dropped, and its `ON`'s conjuncts with it, unread: every
/// position after the source's columns moved down by its width, in the items, the
/// conjuncts, the grouping, the `HAVING` and the sort keys, an aggregate's place among them
/// (`Bound::moved`'s first caller); each conjunct's `on` and `reads` made again, and the
/// places it waits for moved.
fn drop_source(block: &mut Block, t: usize) {
    let width = block.sources[t].width();
    let start = block.starts[t];
    block.sources.remove(t);
    block.joined.remove(t);
    block.starts.remove(t);
    if t < block.merged_runs.len() {
        block.merged_runs.remove(t);
    }
    for s in &mut block.starts[t..] {
        *s -= width;
    }
    let moved = |p: usize| if p >= start + width { p - width } else { p };
    block.conjuncts.retain(|c| c.on != Some(t));
    let place = |w: usize| if w > t { w - 1 } else { w };
    for c in &mut block.conjuncts {
        c.bound.moved(&moved, None);
        c.on = c.on.map(place);
        c.reads = conditions::reads_of(&c.bound, &block.starts);
        // What section 13 made it wait for, when a key went after it ran: nothing reads
        // the source dropped, so no `ON` it waits for does.
        c.waits.retain(|&w| w != t);
        for w in &mut c.waits {
            *w = place(*w);
        }
    }
    for output in &mut block.output {
        output.value.moved(&moved, None);
    }
    for key in &mut block.order {
        key.value.moved(&moved, None);
    }
    if let Some(group) = &mut block.group {
        for key in &mut group.keys {
            key.value.moved(&moved, None);
        }
        for aggregate in &mut group.aggregates {
            if let Some(arg) = &mut aggregate.arg {
                arg.moved(&moved, None);
            }
        }
        if let Some(having) = &mut group.having {
            having.moved(&moved, None);
        }
    }
}

/// The outer joins made inner ones (section 13), until none is: a group is given up where
/// a conjunct of the block's scope reads a member of it and refuses the NULLs of every
/// column of its members, since a row the group filled is then kept by nothing. Each
/// conjunct that can fail and waited for the group, or is of its `ON` and reads none of
/// its members, is given `waits`: the group's members and every source its `ON`'s
/// conjuncts read, so that it is evaluated on no more rows than the outer join evaluated
/// it on. A `LEFT` join made inner allows every order of the loops it allowed; a `RIGHT`
/// join's table, read first while it was outer, goes to the end of the run before it, so
/// under a test's order a group is made inner only where the order given is one the new
/// layout, or its second (section 15), allows.
#[inline(never)]
fn inner(choices: &Choices, block: &mut Block) {
    // The groups, by their join's place, that a test's order keeps outer.
    let mut kept: Vec<usize> = Vec::new();
    loop {
        let layout = Layout::of(&block.joined);
        let width = |w: usize| block.sources[w].width();
        let made = (layout.groups.iter()).position(|g| {
            if kept.contains(&g.by) {
                return false;
            }
            let of_members = |p: usize| {
                (g.members.iter())
                    .any(|&m| (block.starts[m]..block.starts[m] + width(m)).contains(&p))
            };
            (block.conjuncts.iter()).any(|c| {
                layout.inside(c.on).is_empty()
                    && c.reads.iter().any(|r| g.members.contains(r))
                    && c.bound.refuses(&of_members)
            })
        });
        let Some(g) = made else {
            return;
        };
        let group = &layout.groups[g];
        if let LoopOrder::Given(order) = &choices.order {
            let mut joined = block.joined.clone();
            joined[group.by] = Joined::Inner;
            let layout = Layout::of(&joined);
            let allows = layout.allows(order)
                || (layout.crossed(&block.conjuncts)).is_some_and(|l| l.allows(order));
            if !allows {
                kept.push(group.by);
                continue;
            }
        }
        note::fired(Rule::Inner);
        let mut waits: Vec<usize> = group.members.clone();
        for c in &block.conjuncts {
            if c.on == Some(group.by) {
                waits.extend(&c.reads);
            }
        }
        waits.sort_unstable();
        waits.dedup();
        for c in &mut block.conjuncts {
            let reads_a_member = c.reads.iter().any(|r| group.members.contains(r));
            let waited = reads_a_member && !layout.inside(c.on).contains(&g);
            let of_its_on = c.on == Some(group.by) && !reads_a_member;
            if (waited || of_its_on) && c.bound.fails() {
                for &w in &waits {
                    if !c.waits.contains(&w) {
                        c.waits.push(w);
                    }
                }
            }
        }
        block.joined[group.by] = Joined::Inner;
    }
}
