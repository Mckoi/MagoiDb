//! An `IN`'s list (`docs/sql-in-list-plan.md`, sections 2 and 3): its elements as written,
//! and, once a value has reached a list of constants, the same constants sorted, which are
//! searched in place of each element compared in turn.
//!
//! **What is sorted never outlives a change.** The planner changes lists after they are
//! bound (an `OR` made an `IN`, a value put where a column stood), so the elements are
//! private to this module, read freely (`Deref`) and changed through [`List::iter_mut`]
//! alone, which drops the sets first. A new way to change them must do the same.
//!
//! **They are made when the first value that is not NULL needs them**, not when the plan
//! is: the list is final then, one that no row reaches is never sorted, and one whose
//! elements are of two types, which binds only under an operand of no type, that is always
//! NULL, never gets there.

use std::sync::OnceLock;

use sqlparse::Span;

use super::eval::Set;
use super::{Bound, By, Fails};
use crate::model::tables::{Collations, Value};

/// The fewest elements a list of constants is searched from: one of fewer is taken in turn,
/// a search of it gaining little or losing: the user's decision at the gate of
/// `docs/sql-in-list-plan.md`, 22 December 2026. Part ten on the laptop server: at 3 a search
/// is level for an INTEGER found, and from 4 it gains in every type, for a value found and for
/// one not. A value that is always the first written loses at any length, 3 to 4% of a query
/// at 4 elements and 11% at 100.
pub(in crate::sql) const SEARCHED_FROM: usize = 4;

/// [`SEARCHED_FROM`], or the number a test sets for this thread in its place.
#[inline]
pub(super) fn searched_from() -> usize {
    #[cfg(test)]
    if let Some(from) = SEARCHED_FROM_AT.get() {
        return from;
    }
    SEARCHED_FROM
}

#[cfg(test)]
thread_local! {
    /// A number in place of [`SEARCHED_FROM`] for the statements run on this thread.
    pub(in crate::sql) static SEARCHED_FROM_AT: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
    /// The lists sorted on this thread.
    pub(in crate::sql) static LISTS_SORTED: std::cell::Cell<u64> =
        const { std::cell::Cell::new(0) };
    /// The values searched for in a sorted list on this thread.
    pub(in crate::sql) static VALUES_SEARCHED: std::cell::Cell<u64> =
        const { std::cell::Cell::new(0) };
}

/// Runs `run` with lists searched from `from` elements on this thread: 1 for every list of
/// constants, `usize::MAX` for none. What was set before is set again after, a panic too.
#[cfg(test)]
pub(in crate::sql) fn searching_from<T>(from: usize, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<usize>);
    impl Drop for Restore {
        fn drop(&mut self) {
            SEARCHED_FROM_AT.set(self.0);
        }
    }
    let _restore = Restore(SEARCHED_FROM_AT.replace(Some(from)));
    run()
}

/// An `IN`'s list, each element with how it compares with the operand, and what it is
/// searched by. Equal to another whose elements are equal, and its `Debug` form is its
/// elements': what is sorted shows nowhere. A clone starts with nothing sorted.
pub(in crate::sql) struct List {
    elements: Vec<(Bound, By)>,
    /// Made when a value first reaches the list: `None` within for one taken in turn.
    searched: OnceLock<Option<Box<Searched>>>,
}

impl List {
    /// The list of `elements`. Boxed: a `Bound` stays small.
    pub(in crate::sql) fn of(elements: Vec<(Bound, By)>) -> Box<List> {
        Box::new(List {
            elements,
            searched: OnceLock::new(),
        })
    }

    /// The elements, to be changed: the one way to, so that what was sorted is dropped.
    pub(in crate::sql) fn iter_mut(&mut self) -> std::slice::IterMut<'_, (Bound, By)> {
        self.searched = OnceLock::new();
        self.elements.iter_mut()
    }

    /// What the list is searched by, made the first time it is asked for: `None` for a list
    /// taken in turn. Asked only for an operand that is not NULL.
    pub(super) fn searched(&self, collations: &Collations) -> Option<&Searched> {
        (self.searched)
            .get_or_init(|| Searched::of(&self.elements, collations))
            .as_deref()
    }
}

impl std::ops::Deref for List {
    type Target = [(Bound, By)];

    fn deref(&self) -> &Self::Target {
        &self.elements
    }
}

impl Clone for List {
    fn clone(&self) -> Self {
        List {
            elements: self.elements.clone(),
            searched: OnceLock::new(),
        }
    }
}

impl PartialEq for List {
    fn eq(&self, other: &Self) -> bool {
        self.elements == other.elements
    }
}

impl std::fmt::Debug for List {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.elements.fmt(f)
    }
}

/// The constants of a list, by how each compares with the operand: `i IN (1, 2.5)` compares
/// the 1 as an INTEGER and the 2.5 as a number, and each element of TEXT may have a
/// collation of its own, so that one order does not serve them all. Almost every list has
/// one set.
pub(in crate::sql) struct Searched {
    sets: Vec<(By, Set)>,
}

impl Searched {
    /// The sets of `elements`; `None` where one is not a constant, or where two of one `By`
    /// are of two types, which no value is ever compared with.
    #[inline(never)]
    fn of(elements: &[(Bound, By)], collations: &Collations) -> Option<Box<Searched>> {
        if !elements.iter().all(|(e, _)| e.is_const()) {
            return None;
        }
        let mut groups: Vec<(&By, Vec<Value>)> = Vec::new();
        for (element, by) in elements {
            let Bound::Const(value) = element else {
                unreachable!("every element is a constant");
            };
            match groups.iter_mut().find(|(b, _)| *b == by) {
                Some((_, values)) => values.push(value.clone()),
                None => groups.push((by, vec![value.clone()])),
            }
        }
        for (_, values) in &groups {
            let mut types = (values.iter())
                .filter(|v| !v.is_null())
                .map(std::mem::discriminant);
            let first = types.next();
            if types.any(|t| Some(t) != first) {
                return None;
            }
        }
        #[cfg(test)]
        LISTS_SORTED.set(LISTS_SORTED.get() + 1);
        let sets = (groups.into_iter())
            .map(|(by, values)| (by.clone(), Set::of(values, by, collations)))
            .collect();
        Some(Box::new(Searched { sets }))
    }

    /// `x IN (the list)`, `x` not NULL: TRUE if it is in one of the sets, else NULL if a
    /// NULL is in the list, else FALSE.
    #[inline(never)]
    pub(super) fn contains(
        &self,
        x: &Value,
        span: Span,
        collations: &Collations,
    ) -> Fails<Option<bool>> {
        #[cfg(test)]
        VALUES_SEARCHED.set(VALUES_SEARCHED.get() + 1);
        let mut null = false;
        for (by, set) in &self.sets {
            match set.contains(x, by, span, collations)? {
                Some(true) => return Ok(Some(true)),
                Some(false) => {}
                // A later set may still hold it.
                None => null = true,
            }
        }
        Ok(if null { None } else { Some(false) })
    }
}

#[cfg(test)]
mod tests;
