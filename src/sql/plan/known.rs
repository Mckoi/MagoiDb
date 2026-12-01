//! What is known of a block's rows (`docs/sql-planner-form-plan.md`, section 10, and
//! `docs/sql-proofs-plan.md`, section 5): for a query bound, which result columns are never
//! NULL, which sets of them are unique, whether it gives one row at most, and the order
//! its rows reach the tail's sort in; and for a block's row, before its items, of the rows
//! **the block keeps** (those its scope's conjuncts make TRUE): the columns never NULL,
//! the columns fixed to one value and those equal to one another, which sets of columns
//! are a key of its rows, and whether one row at most reaches its grouping or its tail.
//! Read from the schema and the block's shape alone: no row and no length.
//!
//! **The block's scope**: its `WHERE`'s conjuncts and those of every `ON` inside no group.
//! They are true of every row the block keeps: the `WHERE` is evaluated on the joined row,
//! an inner join's `ON` at its table or once the groups it reads are finished.
//!
//! **A unique set takes NULL as equal to NULL**, as `DISTINCT` and a grouping do, so that
//! a unique index counts only where every column of it is NOT NULL: it admits several
//! rows that are NULL in a column of it. **A proof holds in one collation** (assumption
//! 20): a column fixed, or equal to another, in one collation says nothing in another.
//!
//! The pass reads it (`proofs.rs`), and the tests hold it against the rows the reference
//! gives in every oracle (`support::check_known`).

use super::block::{Block, Blocks, Compound};
use super::conditions;
use super::join::{Conjunct, Layout};
use super::order::Facts;
use super::{Choices, Group, Source};
use crate::model::tables::{Column, DEFAULT_COLLATION, Type, Value};
use crate::sql::expr::func::AggregateFn;
use crate::sql::expr::{Bound, By, CompareOp};

/// A set of columns no two rows are equal in, each with the collation its TEXT values are
/// compared by (`None` for the other types); NULL is equal to NULL.
pub(in crate::sql) type Unique = Vec<(usize, Option<String>)>;

/// What is known of every row a query gives, whatever its tables hold.
#[derive(Debug, Clone, Default, PartialEq)]
pub(in crate::sql) struct Known {
    /// For each result column, whether it is never NULL.
    pub(in crate::sql) not_null: Vec<bool>,
    /// Sets of result columns no two rows are equal in.
    pub(in crate::sql) unique: Vec<Unique>,
    /// Whether it gives one row at most.
    pub(in crate::sql) one_row: bool,
    /// The result columns its rows reach the tail's sort in the order of, ascending, each
    /// in this collation: empty where nothing is known.
    pub(in crate::sql) order: Vec<(usize, Option<String>)>,
}

/// What is known of the rows a block keeps, its sources' columns side by side, before its
/// items.
#[derive(Debug, Clone, Default, PartialEq)]
pub(in crate::sql) struct Row {
    /// For each column of the row, whether it is never NULL.
    pub(in crate::sql) not_null: Vec<bool>,
    /// Sets of columns of the row no two rows are equal in.
    pub(in crate::sql) unique: Vec<Unique>,
    /// The columns of one value in every row, each with the collation it is one value in.
    pub(in crate::sql) fixed: Vec<(usize, Option<String>)>,
    /// The classes of the scope's equalities: each with the collation its columns are
    /// equal in, and its columns.
    pub(in crate::sql) classes: Vec<(Option<String>, Vec<usize>)>,
    /// Whether one row at most reaches the grouping or the tail.
    pub(in crate::sql) single: bool,
}

/// What is known of the rows `blocks` give.
pub(in crate::sql) fn of(blocks: &Blocks) -> Known {
    match blocks {
        Blocks::One(block) => of_block(block),
        Blocks::Compound(compound) => of_compound(compound),
    }
}

/// What is known of `block`'s row: [`Scope`]'s facts, and its unique sets: for one source
/// its own; for several each source's that is a key of the rows (section 5), and stage
/// 2's set, each source's first set joined together, where every source has one. Two
/// joined rows equal in that set were made of the same row of each source, and a row of
/// NULLs is equal only to a row of NULLs, which a group gives once for each row around it
/// that nothing of the group matched.
pub(in crate::sql) fn row(block: &Block) -> Row {
    Scope::of(block).row()
}

/// Whether `set`, columns of `block`'s row each with a collation, is a key of the rows it
/// keeps: whether every source is pinned by it (section 5). For the tests: the pass reads
/// [`Scope::key`], its facts read once.
#[cfg_attr(not(test), allow(dead_code))]
pub(in crate::sql) fn key(block: &Block, set: &[(usize, Option<String>)]) -> bool {
    Scope::of(block).key(set)
}

/// The classes and the fixed columns of `block`'s scope, as `order::held` reads them
/// (`docs/sql-ordered-reads-plan.md`, section 3), where the block asks for an order, sort
/// keys and a window or a grouping, and the plan's `joins` is on by `choices`; else none.
/// Its read takes them before it takes the block apart. Not inlined: a block's read, under
/// every level of subqueries, calls it.
#[inline(never)]
pub(in crate::sql) fn facts_asked(choices: &Choices, block: &Block) -> Facts {
    let asks = !block.order.is_empty() || block.group.is_some();
    if !asks || block.window.is_none() || !choices.in_order().joins {
        return Facts::default();
    }
    let scope = Scope::of(block);
    Facts {
        classes: scope.classes,
        fixed: scope.fixed,
    }
}

/// What is known of a block's rows, read once, for its facts and its keys.
pub(in crate::sql) struct Scope<'a> {
    block: &'a Block,
    layout: Layout,
    /// Whether each source is a member of a group an outer join fills.
    filled: Vec<bool>,
    /// The conjuncts of the block's scope.
    scope: Vec<&'a Conjunct>,
    /// Each source's unique sets, as positions of the block's row.
    sets: Vec<Vec<Unique>>,
    not_null: Vec<bool>,
    fixed: Vec<(usize, Option<String>)>,
    classes: Vec<(Option<String>, Vec<usize>)>,
}

impl<'a> Scope<'a> {
    /// The facts of `block`, read from its sources' schemas and its conjuncts.
    pub(in crate::sql) fn of(block: &'a Block) -> Scope<'a> {
        let layout = Layout::of(&block.joined);
        let mut filled = vec![false; block.sources.len()];
        for g in &layout.groups {
            for &m in &g.members {
                filled[m] = true;
            }
        }
        let scope: Vec<&Conjunct> = (block.conjuncts.iter())
            .filter(|c| layout.inside(c.on).is_empty())
            .collect();
        let rows: Vec<Row> = block.sources.iter().map(source).collect();
        let mut not_null = Vec::new();
        let mut sets = Vec::with_capacity(rows.len());
        for (w, r) in rows.into_iter().enumerate() {
            not_null.extend(r.not_null.iter().map(|&n| n && !filled[w]));
            let start = block.starts[w];
            sets.push(
                (r.unique.into_iter())
                    .map(|set| set.into_iter().map(|(p, c)| (start + p, c)).collect())
                    .collect(),
            );
        }
        // A column a conjunct of the scope refuses the NULLs of.
        for c in &scope {
            for p in c.bound.columns() {
                if !not_null[p] && c.bound.refuses(&|q| q == p) {
                    not_null[p] = true;
                }
            }
        }
        let bounds: Vec<&Bound> = scope.iter().map(|c| &c.bound).collect();
        let classes: Vec<(Option<String>, Vec<usize>)> = (conditions::classes(&bounds).into_iter())
            .filter_map(|(by, members)| match by {
                By::Index(collation) => Some((collation.clone(), members)),
                By::Numbers => None,
            })
            .collect();
        let mut fixed: Vec<(usize, Option<String>)> = Vec::new();
        for c in &scope {
            for (p, by, k) in column_equals(&c.bound) {
                let one = match k {
                    Bound::Const(v) => *v != Value::Null,
                    Bound::Outer(_) => true,
                    _ => false,
                };
                if one && !fixed.contains(&(p, by.clone())) {
                    fixed.push((p, by.clone()));
                }
            }
        }
        // A column a class joins to a fixed one, in the class's collation alone.
        loop {
            let mut more = Vec::new();
            for (collation, members) in &classes {
                if !members
                    .iter()
                    .any(|&m| fixed.contains(&(m, collation.clone())))
                {
                    continue;
                }
                for &m in members {
                    let f = (m, collation.clone());
                    if !fixed.contains(&f) && !more.contains(&f) {
                        more.push(f);
                    }
                }
            }
            if more.is_empty() {
                break;
            }
            fixed.extend(more);
        }
        Scope {
            block,
            layout,
            filled,
            scope,
            sets,
            not_null,
            fixed,
            classes,
        }
    }

    /// The source whose columns hold the position `p` of the row.
    fn source_of(&self, p: usize) -> usize {
        (self.block.starts.iter())
            .rposition(|&s| s <= p)
            .expect("a column's source")
    }

    /// Which sources `set` pins (section 5): a source is pinned where one of its unique
    /// sets has every column, in the set's collation, in `set`, or fixed, or equal by a
    /// class of the scope to a column of a source pinned already, or held by a conjunct
    /// of the scope `c = e`, `e` reading no column of the source and only columns of
    /// sources pinned already; or, for a source an outer join fills, held so by a conjunct
    /// of an `ON` inside only groups the source is a member of. A loop that pins sources
    /// until none is added: with `set`'s values given, the first source pinned has one
    /// row at most; each later one is held, column by column of a unique set, to values
    /// that are then given; a filled source that matches nothing gives its one row of
    /// NULLs.
    pub(in crate::sql) fn pinned(&self, set: &[(usize, Option<String>)]) -> Vec<bool> {
        let n = self.block.sources.len();
        let mut pinned = vec![false; n];
        loop {
            let mut added = false;
            for t in 0..n {
                if pinned[t] {
                    continue;
                }
                let held =
                    |p: usize, collation: &Option<String>| self.held(t, p, collation, set, &pinned);
                if (self.sets[t].iter()).any(|u| u.iter().all(|(p, c)| held(*p, c))) {
                    pinned[t] = true;
                    added = true;
                }
            }
            if !added {
                return pinned;
            }
        }
    }

    /// Whether the column `p` of the source `t` is held to one value in `collation` given
    /// the values of `set` and the rows of the sources `pinned`, as [`Self::pinned`] says.
    fn held(
        &self,
        t: usize,
        p: usize,
        collation: &Option<String>,
        set: &[(usize, Option<String>)],
        pinned: &[bool],
    ) -> bool {
        let column = (p, collation.clone());
        if set.contains(&column) || self.fixed.contains(&column) {
            return true;
        }
        let given = |q: usize| {
            let s = self.source_of(q);
            s != t && pinned[s]
        };
        let by_class = (self.classes.iter()).any(|(c, members)| {
            c == collation && members.contains(&p) && members.iter().any(|&q| given(q))
        });
        if by_class {
            return true;
        }
        let held_by = |c: &Conjunct| {
            (column_equals(&c.bound).into_iter())
                .any(|(q, by, e)| q == p && by == collation && e.columns().into_iter().all(given))
        };
        if self.scope.iter().any(|c| held_by(c)) {
            return true;
        }
        self.filled[t]
            && (self.block.conjuncts.iter()).any(|c| {
                let inside = self.layout.inside(c.on);
                !inside.is_empty()
                    && (inside.iter()).all(|&g| self.layout.groups[g].members.contains(&t))
                    && held_by(c)
            })
    }

    /// The unique sets of the source at `t`, as positions of the block's row.
    pub(in crate::sql) fn sets(&self, t: usize) -> &[Unique] {
        &self.sets[t]
    }

    /// Whether `set` is a key of the rows: whether it pins every source.
    pub(in crate::sql) fn key(&self, set: &[(usize, Option<String>)]) -> bool {
        self.pinned(set).iter().all(|&p| p)
    }

    /// The facts as a [`Row`].
    pub(in crate::sql) fn row(&self) -> Row {
        let mut unique: Vec<Unique> = Vec::new();
        if self.sets.len() == 1 {
            unique = self.sets[0].clone();
        } else {
            for sets in &self.sets {
                for set in sets {
                    if !unique.contains(set) && self.key(set) {
                        unique.push(set.clone());
                    }
                }
            }
            if self.sets.iter().all(|s| !s.is_empty()) {
                let joined: Unique = self.sets.iter().flat_map(|s| s[0].clone()).collect();
                if !unique.contains(&joined) {
                    unique.push(joined);
                }
            }
        }
        Row {
            not_null: self.not_null.clone(),
            unique,
            fixed: self.fixed.clone(),
            classes: self.classes.clone(),
            single: self.key(&[]),
        }
    }
}

/// `bound` as `c = e`, a bare column `c` of the row on either side, compared as two values
/// of one type (`By::Index`): the column, its collation and `e`; for two columns, both
/// ways round.
pub(super) fn column_equals(bound: &Bound) -> Vec<(usize, &Option<String>, &Bound)> {
    let Bound::Compare {
        op: CompareOp::Eq,
        left,
        right,
        by: By::Index(collation),
        ..
    } = bound
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Bound::Column(p) = **left {
        out.push((p, collation, &**right));
    }
    if let Bound::Column(p) = **right {
        out.push((p, collation, &**left));
    }
    out.retain(|(p, _, e)| **e != Bound::Column(*p));
    out
}

/// What is known of a source's row: for a table of the partition, a column never NULL
/// where its schema says NOT NULL, and a set unique where a unique index holds exactly its
/// columns and each is NOT NULL, compared by the columns' own collations; for a system
/// table, nothing; for a subquery in `FROM`, still bound, its blocks' [`Known`], its result
/// columns the source's columns.
fn source(source: &Source) -> Row {
    match source {
        Source::Table(table, _) => {
            let columns = table.columns();
            let not_null = columns.iter().map(|c| !c.is_nullable()).collect();
            let unique = (table.indexes())
                .filter(|ix| ix.is_unique())
                .filter_map(|ix| {
                    (ix.columns().iter())
                        .map(|name| {
                            let p = columns.iter().position(|c| c.name() == name)?;
                            let column = &columns[p];
                            (!column.is_nullable()).then(|| (p, own_collation(column)))
                        })
                        .collect::<Option<Unique>>()
                })
                .collect();
            Row {
                not_null,
                unique,
                ..Row::default()
            }
        }
        Source::System(table, _) => Row {
            not_null: vec![false; table.columns().len()],
            ..Row::default()
        },
        Source::Derived(derived) => match &derived.bound {
            Some(blocks) => {
                let known = of(blocks);
                Row {
                    not_null: known.not_null,
                    unique: known.unique,
                    ..Row::default()
                }
            }
            None => Row {
                not_null: vec![false; derived.columns.len()],
                ..Row::default()
            },
        },
    }
}

/// The collation `column`'s TEXT values are compared by in its index: its own, else
/// `binary`; `None` for any other type.
fn own_collation(column: &Column) -> Option<String> {
    match column.ty() {
        Type::Text => Some(column.collation().unwrap_or(DEFAULT_COLLATION).to_string()),
        _ => None,
    }
}

/// What is known of the rows `block` gives (section 10, "A block's rows"; the proofs plan,
/// section 5): a result column never NULL where its column is; a plain block's unique sets
/// from its row's; one row at most for one row reaching the tail; the order of a
/// grouping's keys, or of a `SELECT DISTINCT`'s result columns.
pub(super) fn of_block(block: &Block) -> Known {
    let row = row(block);
    let width = row.not_null.len();
    let group = block.group.as_ref();
    // An aggregate query with no `GROUP BY`: over no rows, one group of NULLs.
    let no_keys = group.is_some_and(|g| g.keys.is_empty());
    let not_null = (block.output.iter())
        .map(|o| match &o.value {
            Bound::Const(value) => *value != Value::Null,
            Bound::Column(p) if *p < width => !no_keys && row.not_null[*p],
            Bound::Column(p) => group.is_some_and(|g| {
                (g.aggregates.get(p - width)).is_some_and(|a| a.function == AggregateFn::Count)
            }),
            _ => false,
        })
        .collect();
    let unique = match (&block.distinct, group) {
        (Some(by), _) => vec![by.iter().cloned().enumerate().collect()],
        (None, Some(group)) => keys(block, group, width).into_iter().collect(),
        (None, None) => (row.unique.iter())
            .filter_map(|set| {
                (set.iter())
                    .map(|(p, c)| Some((result_column(block, *p)?, c.clone())))
                    .collect::<Option<Unique>>()
            })
            .collect(),
    };
    let one_row = no_keys || block.window.is_some_and(|w| w.count <= 1) || row.single;
    let order = match (&block.distinct, group) {
        // The executor's map gives a `DISTINCT`'s rows in the order of its result columns.
        (Some(by), _) => by.iter().cloned().enumerate().collect(),
        // Groups read backwards come last first (`docs/sql-ordered-reads-plan.md`,
        // section 12), set by the pass after it reads this.
        (None, Some(group)) if !group.keys.is_empty() && !group.backward => {
            let mut order = Vec::new();
            for key in &group.keys {
                match (block.output.iter()).position(|o| o.value.same(&key.value)) {
                    Some(i) => order.push((i, key.collation.clone())),
                    None => break,
                }
            }
            order
        }
        _ => Vec::new(),
    };
    Known {
        not_null,
        unique,
        one_row,
        order,
    }
}

/// The result column that is the bare column `p` of `block`'s row, if one is.
fn result_column(block: &Block, p: usize) -> Option<usize> {
    (block.output.iter()).position(|o| o.value == Bound::Column(p))
}

/// The unique set a grouping with a `GROUP BY` makes: the result columns that are its
/// keys, by the keys' collations, where every key is a bare column of the row of `width`
/// columns and a result column.
fn keys(block: &Block, group: &Group, width: usize) -> Option<Unique> {
    if group.keys.is_empty() {
        return None;
    }
    (group.keys.iter())
        .map(|key| match key.value {
            Bound::Column(p) if p < width => {
                Some((result_column(block, p)?, key.collation.clone()))
            }
            _ => None,
        })
        .collect()
}

/// What is known of the rows a compound gives: a column never NULL where it is in every
/// arm; all the columns unique where every arm's rows are given once, by its `by`; nothing
/// else.
fn of_compound(compound: &Compound) -> Known {
    let arms: Vec<Known> = compound.arms.iter().map(of_block).collect();
    let not_null = (0..compound.output.len())
        .map(|c| {
            arms.iter()
                .all(|a| a.not_null.get(c).copied().unwrap_or(false))
        })
        .collect();
    let unique = match compound.once == compound.arms.len() {
        true => vec![compound.by.iter().cloned().enumerate().collect()],
        false => Vec::new(),
    };
    Known {
        not_null,
        unique,
        one_row: false,
        order: Vec::new(),
    }
}
