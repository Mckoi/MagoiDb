//! The numbers a plan is made with (`docs/sql-estimate-plan.md`, section 3): the one place
//! the planner reads a number of the data. The gather reads a block's numbers into a
//! [`Numbers`]; the estimate is a function of the sources, the conjuncts, the numbers and
//! the constants, and reads nothing itself, so that a test can call it with any numbers.
//!
//! Today the numbers are the sources' lengths. The plans after this one put counts
//! (`docs/sql-counts-plan.md`) and statistics (`docs/sql-statistics-plan.md`) here, read by
//! the same gather.

use super::choose::UNCOUNTED_ROWS;
use super::{Node, Source, estimate, index};
use crate::magoi::Connector;
use crate::model::tables::Tx;
use crate::sql::exec::note;
use crate::sql::{Error, names};

/// What a block's plan is made with: each source's length, in the order written.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) struct Numbers {
    pub(in crate::sql) lengths: Vec<u64>,
}

/// The numbers of `sources`, read in `tx`: each one's length, as `Tx::index_len` of the
/// first index the handle can open, since every row of a table is in each of its indexes;
/// [`UNCOUNTED_ROWS`] for a table with none; the rows its module makes for a system table;
/// a subquery in `FROM`'s the rows its estimate gives, rounded up
/// (`docs/sql-estimate-plan.md`, section 6). No row is read. A loop over the sources, not
/// inlined: it sits under every level of subqueries.
#[inline(never)]
pub(in crate::sql) fn gather<C: Connector>(
    tx: &Tx<C>,
    sources: &[Source],
) -> Result<Numbers, Error> {
    let collations = tx.db().collations();
    let mut lengths = Vec::with_capacity(sources.len());
    for source in sources {
        lengths.push(match source {
            Source::Table(table, _) => {
                let first =
                    (table.indexes()).find(|ix| index::can_open(ix, table.columns(), collations));
                match first {
                    Some(ix) => {
                        note::length();
                        tx.index_len(table, ix.name())?
                    }
                    None => UNCOUNTED_ROWS,
                }
            }
            Source::System(system, _) => {
                let schemas = names::schemas(tx, system.reads_schemas())?;
                system.rows(&schemas).len() as u64
            }
            Source::Derived(derived) => match estimate::of(&derived.node) {
                e if e.is_none() => derived_length(&derived.node),
                e => e.rows.ceil() as u64,
            },
        });
    }
    Ok(Numbers { lengths })
}

/// The length of a subquery in `FROM` whose plan holds no estimate, the reference's
/// (`docs/sql-subqueries-plan.md`, section 10 and assumption 17): 1 for an aggregate query
/// with no `GROUP BY`, else
/// [`UNCOUNTED_ROWS`] or its `LIMIT`'s count if that is less; for a compound
/// (`docs/sql-union-plan.md`, assumption 9), the sum of its arms' lengths, saturating,
/// or its `LIMIT`'s count if that is less. Nothing is read.
fn derived_length(node: &Node) -> u64 {
    let (window, group) = match node {
        Node::Query { window, group, .. } | Node::Join { window, group, .. } => (window, group),
        Node::Union(union) => {
            let arms = (union.arms.iter())
                .fold(0, |sum: u64, arm| sum.saturating_add(derived_length(arm)));
            return union.window.map_or(arms, |w| w.count.min(arms));
        }
        _ => unreachable!("a subquery plans as a query"),
    };
    if group.as_ref().is_some_and(|g| g.keys.is_empty()) {
        return 1;
    }
    window.map_or(UNCOUNTED_ROWS, |w| w.count.min(UNCOUNTED_ROWS))
}
