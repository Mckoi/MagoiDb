//! What is known of a block's rows (`docs/sql-planner-form-plan.md`, section 10): for a
//! query bound, which result columns are never NULL, which sets of them are unique,
//! whether it gives one row at most, and the order its rows reach the tail's sort in;
//! and for a block's row, before its items, the first two. Read from the schema and the
//! block's shape alone: no row and no length.
//!
//! It is deliberately short of what could be known (section 10's last paragraph): a column
//! a `WHERE` refuses the NULLs of, an equality that makes a join one row for each outer
//! row, a sort key held to one value, and the classes of equal columns are left to the
//! stages that use them.
//!
//! **A unique set takes NULL as equal to NULL**, as `DISTINCT` and a grouping do, so that
//! a unique index counts only where every column of it is NOT NULL: it admits several
//! rows that are NULL in a column of it.
//!
//! Nothing calls it yet but the tests, which hold it against the rows the reference
//! gives in every oracle (`support::check_known`).

#![cfg_attr(not(test), allow(dead_code))]

use std::collections::BTreeSet;

use super::block::{Block, Blocks, Compound};
use super::join::Layout;
use super::{Group, Source};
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

/// What is known of a block's row, its sources' columns side by side, before its items:
/// what a join proved away asks.
#[derive(Debug, Clone, Default, PartialEq)]
pub(in crate::sql) struct Row {
    /// For each column of the row, whether it is never NULL.
    pub(in crate::sql) not_null: Vec<bool>,
    /// Sets of columns of the row no two rows are equal in.
    pub(in crate::sql) unique: Vec<Unique>,
}

/// What is known of the rows `blocks` give.
pub(in crate::sql) fn of(blocks: &Blocks) -> Known {
    match blocks {
        Blocks::One(block) => of_block(block),
        Blocks::Compound(compound) => of_compound(compound),
    }
}

/// What is known of `block`'s row: its sources' rows side by side, a source inside a group
/// an outer join fills with no column never NULL; for one source its unique sets, for
/// several one set, each source's first set joined together, where every source has one.
/// Two joined rows equal in that set were made of the same row of each source, and a
/// row of NULLs is equal only to a row of NULLs, which a group gives once for each row
/// around it that nothing of the group matched.
pub(in crate::sql) fn row(block: &Block) -> Row {
    let layout = Layout::of(&block.joined);
    let filled: BTreeSet<usize> = (layout.groups.iter())
        .flat_map(|g| g.members.iter().copied())
        .collect();
    let rows: Vec<Row> = block.sources.iter().map(source).collect();
    let mut not_null = Vec::new();
    for (w, r) in rows.iter().enumerate() {
        let filled = filled.contains(&w);
        not_null.extend(r.not_null.iter().map(|&n| n && !filled));
    }
    let unique = if rows.len() == 1 {
        rows[0].unique.clone()
    } else if rows.iter().all(|r| !r.unique.is_empty()) {
        let joined = (rows.iter().enumerate())
            .flat_map(|(w, r)| {
                let start = block.starts[w];
                r.unique[0].iter().map(move |(p, c)| (start + p, c.clone()))
            })
            .collect();
        vec![joined]
    } else {
        Vec::new()
    };
    Row { not_null, unique }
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
            Row { not_null, unique }
        }
        Source::System(table, _) => Row {
            not_null: vec![false; table.columns().len()],
            unique: Vec::new(),
        },
        Source::Derived(derived) => match &derived.bound {
            Some(blocks) => {
                let known = of(blocks);
                Row {
                    not_null: known.not_null,
                    unique: known.unique,
                }
            }
            None => Row {
                not_null: vec![false; derived.columns.len()],
                unique: Vec::new(),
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

/// What is known of the rows `block` gives (section 10, "A block's rows").
fn of_block(block: &Block) -> Known {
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
    let one_row = no_keys
        || block.window.is_some_and(|w| w.count <= 1)
        || (block.sources.len() == 1
            && (row.unique.iter()).any(|set| {
                (set.iter()).all(|(p, c)| (block.conjuncts.iter()).any(|k| held(&k.bound, *p, c)))
            }));
    let order = match group {
        Some(group) if !group.keys.is_empty() && block.distinct.is_none() => {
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

/// Whether `conjunct` holds the column `p` to one value: `c = k` in the column's own order,
/// `collation` its, `k` a constant that is not NULL or a captured value.
fn held(conjunct: &Bound, p: usize, collation: &Option<String>) -> bool {
    let Bound::Compare {
        op: CompareOp::Eq,
        left,
        right,
        by: By::Index(by),
        ..
    } = conjunct
    else {
        return false;
    };
    let one = |k: &Bound| match k {
        Bound::Const(value) => *value != Value::Null,
        Bound::Outer(_) => true,
        _ => false,
    };
    let column = Bound::Column(p);
    by == collation && ((**left == column && one(right)) || (**right == column && one(left)))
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
