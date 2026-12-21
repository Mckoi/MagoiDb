//! Planning a compound query (`docs/sql-union-plan.md`, sections 4 and 5): two `SELECT`s
//! or more joined by `UNION` or `UNION ALL`, with one `ORDER BY` and one `LIMIT` after
//! the last.
//!
//! - **Each arm** is bound as a query of one `SELECT` with no tail
//!   ([`query::planned`]), from left to right, to a [`Block`]; its index is picked by its
//!   own `WHERE` when the read half reads it (`block.rs`). The arms are lent the
//!   compound's one [`Around`] in turn, so that the arms of a compound that is a subquery
//!   capture through one numbering. An arm on one table that neither groups nor is a
//!   `SELECT DISTINCT` is marked to read its ids in row id order (`by_row_id`), so that
//!   the row a plain `UNION` keeps of equal ones, and the rows a `LIMIT` alone takes, are
//!   the same by any access.
//! - **The result's columns** (section 4), once every arm is planned: as many in every
//!   arm; the first arm's names; each column of one type across the arms, an untyped
//!   NULL fitting any; a TEXT column's collation settled over all the arms as a
//!   comparison settles it, under `UNION ALL` too.
//! - **The tail**: the sort keys bound by a binder of no columns and one alias for each
//!   result column, whose value is the column of the result row; the window as a
//!   query's. Under a `UNION ALL` alone it is carried into the arms where it may be
//!   ([`tails`]); else nothing of it reaches an arm.

use sqlparse::Span;
use sqlparse::ast::{CompoundOp, Ident, Query, Select};

use super::block::{Block, Blocks, Compound};
use super::from::{MERGE_HEIGHT, MERGE_NODES};
use super::query::{self, Tree, check_forms, table_span};
use super::{Cx, Key, Output, Planned, Window, order};
use crate::engine::Connector;
use crate::model::tables::{Collations, DEFAULT_COLLATION, Type};
use crate::sql::expr::Bound;
use crate::sql::expr::bind::{Alias, Around, Binder, Origin, Part, Typed};
use crate::sql::{Error, NameError};

/// An arm whose number of columns is not the first arm's, at its first table's name.
pub(in crate::sql) const COUNTS: &str = "the SELECTs of a UNION give different numbers of columns";

/// An arm's item of another type than the column's, at the item.
pub(in crate::sql) const TYPES: &str = "the SELECTs of a UNION give a column values of one type";

/// A second collation written for a column, of another name, at its name.
pub(in crate::sql) const WRITTEN: &str = "two collations written for one column of a UNION";

/// Two columns' own collations that differ, none written, at the later arm's item.
pub(in crate::sql) const OWN: &str =
    "a column of a UNION from columns of different collations: write COLLATE";

/// An arm bound: its block, each result column's origin and span, and the span of the
/// name of its first table in `FROM` (a subquery's alias there), where a refusal with no
/// item is made.
struct Arm {
    block: Block,
    origins: Vec<Option<Origin>>,
    spans: Vec<Option<Span>>,
    table: Span,
}

impl Arm {
    /// The span a refusal of its column `c` is made at: its item's, or its first
    /// table's name for a column of `*` or `t.*`.
    fn at(&self, c: usize) -> Span {
        self.spans[c].unwrap_or(self.table)
    }

    /// Its result columns.
    fn output(&self) -> &[Output] {
        &self.block.output
    }
}

/// A result column settled over the arms: its type, the span of the item that gave it
/// its type (the first arm's for a column of no type, `None` for a column of `*`), and
/// where its collation comes from.
struct Settled {
    ty: Option<Type>,
    span: Option<Span>,
    origin: Option<Origin>,
}

/// The bind half of `query`, a compound, with `around` it: what
/// [`bound`](query::bound) gives. Each arm, from left to right, bound with no tail and
/// lent `around`: its forms walked again for whether it groups (reading nothing, and
/// failing nowhere the walk of the compound let through), then bound as a query of one
/// `SELECT`. Then the rest, by [`finished`]. The read half reads each arm with the
/// choices a subquery takes (`block.rs`).
///
/// **This frame sits under every level of a subquery that is a compound** while its arm
/// is bound (section 8), so it holds as little as it can: every value a debug build
/// gives a slot of its own, the arm's block once, and what is done with each arm is
/// [`kept`]'s, after it. Measured in a debug build, with the rest of the plan in this
/// frame it took some 7 KB of stack a level, and a function of its own for an arm some 4
/// KB more: compounds nested 16 deep as scalar subqueries then needed 640 KiB.
#[inline(never)]
pub(super) fn planned<C: Connector>(
    cx: &Cx<'_, C>,
    query: &Query,
    mut around: Around<'_>,
) -> Result<Planned, Error> {
    let mut arms = Vec::with_capacity(query.compounds.len() + 1);
    for a in 0..=query.compounds.len() {
        let select = match a {
            0 => &query.select,
            _ => &query.compounds[a - 1].select,
        };
        let grouped = check_forms(select)?;
        let tree = Tree {
            select,
            order_by: &[],
            limit: None,
        };
        let mut arm = query::planned(cx, tree, grouped, around.lend());
        kept(&mut arm, select, &mut arms)?;
    }
    finished(cx, query, arms, around)
}

/// The arm `select`, bound or its error, taken from `arm` and pushed to `arms`, marked to
/// read in row id order where it is on one table and neither groups nor is a `SELECT
/// DISTINCT`. Not inlined, and given the arm by reference, so that nothing of it is in
/// [`planned`]'s frame: `planned` holds the one `Result` the arm's binding writes into,
/// and this takes it from there, leaving an error in its place that nothing reads. An
/// `Option` around it would be a second slot of its size in `planned`'s frame (a debug
/// build makes `Some(..)` of the call's result a value of its own).
#[inline(never)]
fn kept(
    arm: &mut Result<Planned, Error>,
    select: &Select,
    arms: &mut Vec<Arm>,
) -> Result<(), Error> {
    let taken = Err(Error::Unsupported {
        what: "an arm taken",
        span: None,
    });
    let Planned {
        blocks,
        origins,
        spans,
    } = std::mem::replace(arm, taken)?;
    let Blocks::One(block) = blocks else {
        unreachable!("an arm is one SELECT");
    };
    let mut block = *block;
    block.by_row_id = block.sources.len() == 1 && block.group.is_none() && block.distinct.is_none();
    arms.push(Arm {
        block,
        origins,
        spans,
        table: table_span(&select.from[0].table),
    });
    Ok(())
}

/// The rest of the compound `query` once its `arms` are bound: the counts, each result
/// column, the sort keys and the window, with `around` it.
#[inline(never)]
fn finished<C: Connector>(
    cx: &Cx<'_, C>,
    query: &Query,
    arms: Vec<Arm>,
    around: Around<'_>,
) -> Result<Planned, Error> {
    let collations = cx.tx.db().collations();
    let width = arms[0].output().len();
    if let Some(arm) = (arms[1..].iter()).find(|a| a.output().len() != width) {
        return Err(Error::Invalid {
            what: COUNTS,
            span: arm.table,
        });
    }
    // The arms up to the one after the last plain `UNION` give their rows once.
    let once = match (query.compounds.iter()).rposition(|c| c.op == CompoundOp::Union) {
        Some(i) => i + 2,
        None => 0,
    };
    let mut output = Vec::with_capacity(width);
    let mut origins = Vec::with_capacity(width);
    let mut spans = Vec::with_capacity(width);
    let mut by = Vec::new();
    for c in 0..width {
        let settled = settled(&arms, c)?;
        if once > 0 {
            by.push(compared_by(collations, &arms[0], c, &settled)?);
        }
        output.push(Output {
            name: arms[0].output()[c].name.clone(),
            ty: settled.ty,
            value: Bound::Column(c),
        });
        origins.push(settled.origin);
        spans.push(settled.span);
    }
    // The sort keys, against the result row: each result column an alias, there being no
    // column before it; a name none has looked for around a subquery, as any sort key's.
    // A result column is a column of its settled collation (section 4), though a
    // `COLLATE` settled it, as it is to a query around the compound in `FROM`.
    let mut binder = Binder::joined(collations, &[], Vec::new(), cx.params, around, cx);
    for (c, out) in output.iter().enumerate() {
        let own = match &origins[c] {
            Some(Origin::Written { name, .. } | Origin::Column(name)) => {
                Some(Origin::Column(name.clone()))
            }
            None => None,
        };
        binder.push_alias(Alias {
            name: Ident {
                name: out.name.as_str().into(),
                quoted: false,
                span: arms[0].at(c),
            },
            typed: Typed::result_column(c, out.ty, own),
            aggregate: false,
        });
    }
    binder.part(Part::Having);
    let keys = order::keys(&mut binder, collations, &query.order_by)?;
    let mut binder = binder.without_columns();
    let window = order::window(&mut binder, collations, query.limit.as_ref())?;
    let compound = Compound {
        arms: arms.into_iter().map(|a| a.block).collect(),
        once,
        by,
        output,
        order: keys,
        window,
    };
    Ok(Planned {
        blocks: Blocks::Compound(Box::new(compound)),
        origins,
        spans,
    })
}

/// The result column `c` over the arms, from left to right (section 4): its type that of
/// the first arm whose item has one, another type in a later arm refused at its item;
/// then, for TEXT, its collation.
fn settled(arms: &[Arm], c: usize) -> Result<Settled, Error> {
    let mut ty = None;
    let mut span = arms[0].spans[c];
    for arm in arms {
        match (ty, arm.output()[c].ty) {
            (_, None) => {}
            (None, Some(t)) => {
                ty = Some(t);
                span = arm.spans[c];
            }
            (Some(a), Some(b)) if a == b => {}
            (Some(a), Some(b)) => {
                return Err(Error::Type {
                    what: TYPES,
                    found: vec![Some(a), Some(b)],
                    span: arm.at(c),
                });
            }
        }
    }
    let origin = match ty {
        Some(Type::Text) => collation(arms, c)?,
        _ => None,
    };
    Ok(Settled { ty, span, origin })
}

/// Where a TEXT result column's collation comes from, over all the arms together, as a
/// comparison settles two operands: a written one, all of one name (two names refused
/// at the second); else the columns' own, all of one name (two refused at the later
/// arm's item); else none.
fn collation(arms: &[Arm], c: usize) -> Result<Option<Origin>, Error> {
    let mut written: Option<&Origin> = None;
    for arm in arms {
        let Some(origin @ Origin::Written { name, span }) = &arm.origins[c] else {
            continue;
        };
        match written {
            None => written = Some(origin),
            Some(Origin::Written { name: first, .. }) if first != name => {
                return Err(Error::Invalid {
                    what: WRITTEN,
                    span: *span,
                });
            }
            Some(_) => {}
        }
    }
    if let Some(written) = written {
        return Ok(Some(written.clone()));
    }
    let mut own: Option<&str> = None;
    for arm in arms {
        let Some(Origin::Column(name)) = &arm.origins[c] else {
            continue;
        };
        match own {
            None => own = Some(name),
            Some(first) if first != name => {
                return Err(Error::Invalid {
                    what: OWN,
                    span: arm.at(c),
                });
            }
            Some(_) => {}
        }
    }
    Ok(own.map(|name| Origin::Column(name.to_string())))
}

/// The collation a plain `UNION` compares the result column `c` by, as a `SELECT
/// DISTINCT` compares its own: for TEXT the settled one, `binary` for none; one the
/// handle lacks refused at the first arm's item, or its first table's name; `None` for
/// any other type.
fn compared_by(
    collations: &Collations,
    first: &Arm,
    c: usize,
    settled: &Settled,
) -> Result<Option<String>, Error> {
    if settled.ty != Some(Type::Text) {
        return Ok(None);
    }
    let name = match &settled.origin {
        Some(Origin::Written { name, .. } | Origin::Column(name)) => name.as_str(),
        None => DEFAULT_COLLATION,
    };
    if !collations.contains(name) {
        return Err(Error::name(NameError::NoCollation, name, first.at(c)));
    }
    Ok(Some(name.to_string()))
}

/// The compound's tail carried into its arms (`docs/sql-ordered-reads-plan.md`, section
/// 11): where every arm is appended, none is `ordered` and none has a tail of its own, the
/// compound has sort keys and a window, every key is a bare result column, and in every arm
/// the items at the keys' columns hold no subquery and are within `MERGE_NODES` and
/// `MERGE_HEIGHT`, measured before anything is cloned, each arm is given those items as its
/// keys, in the compound's collations and directions, an item that is a constant left out
/// (its rows tie in that key), and the window of no offset and the compound's end. The
/// compound still sorts what its arms give and cuts its window. Not inlined: it sits under
/// every level of subqueries that are compounds.
#[inline(never)]
pub(super) fn tails(compound: &mut Compound) {
    let Some(window) = compound.window else {
        return;
    };
    let bare = (compound.arms.iter())
        .all(|arm| !arm.ordered && arm.order.is_empty() && arm.window.is_none());
    if compound.once != 0 || compound.order.is_empty() || !bare {
        return;
    }
    let mut columns = Vec::with_capacity(compound.order.len());
    for key in &compound.order {
        match key.value {
            Bound::Column(c) => columns.push(c),
            _ => return,
        }
    }
    for arm in &compound.arms {
        let mut nodes = 0;
        for &c in &columns {
            let item = &arm.output[c].value;
            if item.holds_subquery() || item.height() > MERGE_HEIGHT {
                return;
            }
            nodes += item.nodes();
            if nodes > MERGE_NODES {
                return;
            }
        }
    }
    let end = Window {
        offset: 0,
        count: window.wanted(),
    };
    for arm in &mut compound.arms {
        let keys: Vec<Key> = (compound.order.iter().zip(&columns))
            .filter(|(_, c)| !arm.output[**c].value.is_const())
            .map(|(key, &c)| Key {
                value: arm.output[c].value.clone(),
                collation: key.collation.clone(),
                descending: key.descending,
            })
            .collect();
        arm.order = keys;
        arm.window = Some(end);
    }
}
