//! The aggregates (`docs/sql-aggregates-plan.md`, sections 4 and 12): a call of one as
//! the binder leaves it ([`Aggregate`]), and its state for one group as plain code over
//! values ([`State`]: begun, given each row's value, ended), with the set of values a
//! `DISTINCT` inside one keeps.
//!
//! - **NULLs are passed over** by all but `count(*)`, which counts rows.
//! - **`sum` of INTEGERs is exact**: kept in an `i128`, which no number of `i64`s can
//!   overflow, and refused as `integer overflow` only if the sum ends outside `i64`, so
//!   that it does not depend on the order of the rows. A REAL `sum` adds in the order
//!   the rows come, row id order.
//! - **`avg`** is the sum divided by the number of values, as REALs.
//! - **`min` and `max`** compare by `Collations::compare`, the order of a sort key, and
//!   of values that tie keep the first.
//! - **`DISTINCT` inside** keeps the values that differ in that same order, each the
//!   first met; it changes nothing in `min` and `max`, which keep no set.

use std::cmp::Ordering;
use std::collections::BTreeSet;

use sqlparse::Span;

use super::func::AggregateFn;
use super::{Bound, Fails};
use crate::model::tables::{Collations, Value};
use crate::sql::Error;
use crate::sql::exec::join::held_bytes;

/// A call of an aggregate, bound: what it computes, its argument over the source row
/// (`None` for `count(*)`), whether `DISTINCT` was written inside, the collation its
/// TEXT values are compared by where they are compared (`min`, `max`, a `DISTINCT`),
/// and its span, at which a `sum` fails.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) struct Aggregate {
    pub(in crate::sql) function: AggregateFn,
    pub(in crate::sql) arg: Option<Bound>,
    pub(in crate::sql) distinct: bool,
    pub(in crate::sql) collation: Option<String>,
    pub(in crate::sql) span: Span,
}

/// A list of values ordered as a sort key's are, each by `Collations::compare` in its
/// collation, left to right: a group's keys, a result row for a `DISTINCT`, or one
/// value of a `DISTINCT` inside an aggregate. Two are equal when every value is, so
/// that NULL equals NULL and `-0.0` is not `0.0`.
pub(in crate::sql) struct Ordered<'a> {
    pub(in crate::sql) values: Vec<Value>,
    by: &'a [Option<String>],
    collations: &'a Collations,
}

impl<'a> Ordered<'a> {
    /// `values`, each compared by the collation at its place in `by`.
    pub(in crate::sql) fn new(
        values: Vec<Value>,
        by: &'a [Option<String>],
        collations: &'a Collations,
    ) -> Self {
        Self {
            values,
            by,
            collations,
        }
    }
}

impl Ord for Ordered<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        for ((x, y), collation) in self.values.iter().zip(&other.values).zip(self.by) {
            let o = self
                .collations
                .compare(collation.as_deref(), x, y)
                .expect("values of one type, in a collation the handle has");
            if o != Ordering::Equal {
                return o;
            }
        }
        Ordering::Equal
    }
}

impl PartialOrd for Ordered<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Ordered<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Ordered<'_> {}

/// An aggregate's state for one group.
pub(in crate::sql) struct State<'a> {
    function: AggregateFn,
    span: Span,
    /// The one collation the values are compared by.
    by: &'a [Option<String>],
    collations: &'a Collations,
    /// The values met, for a `DISTINCT` in `count`, `sum` or `avg`.
    seen: Option<BTreeSet<Ordered<'a>>>,
    /// The rows of `count(*)`; else the values taken, NULLs and repeats passed over.
    count: u64,
    /// The exact sum of the INTEGERs taken.
    integer: i128,
    /// The sum of the REALs taken, `None` before the first.
    real: Option<f64>,
    /// The least or the greatest value so far, for `min` and `max`.
    extreme: Option<Value>,
    /// The bytes of the values it keeps, a `DISTINCT`'s or the extreme.
    held: u64,
}

impl<'a> State<'a> {
    /// The state of `aggregate` for a group with no row yet.
    pub(in crate::sql) fn new(aggregate: &'a Aggregate, collations: &'a Collations) -> Self {
        let keeps_set = aggregate.distinct && !aggregate.function.orders();
        Self {
            function: aggregate.function,
            span: aggregate.span,
            by: std::slice::from_ref(&aggregate.collation),
            collations,
            seen: keeps_set.then(BTreeSet::new),
            count: 0,
            integer: 0,
            real: None,
            extreme: None,
            held: 0,
        }
    }

    /// The bytes of the values it keeps, as a held row's are counted.
    pub(in crate::sql) fn held(&self) -> u64 {
        self.held
    }

    /// A row of the group, for `count(*)`.
    pub(in crate::sql) fn take_row(&mut self) {
        self.count += 1;
    }

    /// The argument's value for a row of the group. Whether it became the least, for
    /// `min`, or the greatest, for `max`: never for a NULL or a value that ties.
    pub(in crate::sql) fn take(&mut self, value: &Value) -> bool {
        if value.is_null() {
            return false;
        }
        if let Some(seen) = &mut self.seen {
            if !seen.insert(Ordered::new(vec![value.clone()], self.by, self.collations)) {
                return false;
            }
            self.held += held_bytes(std::slice::from_ref(value));
        }
        self.count += 1;
        match (self.function, value) {
            (AggregateFn::Count, _) => false,
            (AggregateFn::Sum | AggregateFn::Avg, Value::Integer(i)) => {
                self.integer += i128::from(*i);
                false
            }
            (AggregateFn::Sum | AggregateFn::Avg, Value::Real(r)) => {
                self.real = Some(self.real.unwrap_or(-0.0) + r);
                false
            }
            (AggregateFn::Min | AggregateFn::Max, _) => {
                let wanted = if self.function == AggregateFn::Min {
                    Ordering::Less
                } else {
                    Ordering::Greater
                };
                let better = match &self.extreme {
                    None => true,
                    Some(extreme) => {
                        let o = self
                            .collations
                            .compare(self.by[0].as_deref(), value, extreme)
                            .expect("values of one type, in a collation the handle has");
                        o == wanted
                    }
                };
                if better {
                    self.extreme = Some(value.clone());
                    self.held = held_bytes(std::slice::from_ref(value));
                }
                better
            }
            (AggregateFn::Sum | AggregateFn::Avg, other) => {
                unreachable!("the binder lets only numbers into `sum` and `avg`, not {other:?}")
            }
        }
    }

    /// The aggregate's result for the group: `count` its count, `sum` and `avg` NULL
    /// over no value, `min` and `max` NULL over no value. An INTEGER `sum` outside
    /// `i64` is `integer overflow`, at the call.
    pub(in crate::sql) fn end(self) -> Fails<Value> {
        let count = i64::try_from(self.count).unwrap_or(i64::MAX);
        Ok(match self.function {
            AggregateFn::Count => Value::Integer(count),
            _ if self.count == 0 => Value::Null,
            AggregateFn::Sum => match self.real {
                Some(real) => Value::Real(real),
                None => match i64::try_from(self.integer) {
                    Ok(sum) => Value::Integer(sum),
                    Err(_) => {
                        return Err(Box::new(Error::Evaluation {
                            what: "integer overflow",
                            span: self.span,
                        }));
                    }
                },
            },
            AggregateFn::Avg => {
                let sum = self.real.unwrap_or(self.integer as f64);
                Value::Real(sum / self.count as f64)
            }
            AggregateFn::Min | AggregateFn::Max => self.extreme.unwrap_or(Value::Null),
        })
    }
}
