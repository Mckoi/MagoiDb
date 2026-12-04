//! `LIKE` (`docs/sql-functions-plan.md`, section 8): a pattern read into its parts, its
//! stem, and the matcher.
//!
//! - **A pattern** is read as characters: `%` any characters, none included; `_` any
//!   one character; any other a literal, which matches one character equal to it in the
//!   collation, the two compared as strings of one character. There is no escape
//!   character unless `ESCAPE` gives one: then the escape and any character after it is
//!   that character, as a literal. The escape must be one character, and is found in
//!   the pattern exactly, by code point.
//! - **The whole value must match.**
//! - **The matcher** goes through the value once, keeping the place of the last `%` and
//!   where the value stood then, and goes back there when a later part fails: it does
//!   not recurse, and its work is bounded by the length of the value times the length of
//!   the pattern. One `LIKE` can run for hours so, and no row passes meanwhile: every
//!   [`STEPS`] it asks whether it is to stop (`docs/sql-stop-plan.md`, section 4).
//! - **The stem** is the pattern's literals before its first wildcard: what an index
//!   reads (`plan/index.rs`).

use std::cmp::Ordering;

use sqlparse::Span;

use super::eval::Env;
use super::{Bound, Fails};
use crate::model::tables::{Collations, Value};
use crate::sql::Error;

/// How many steps the matcher takes between two looks at whether it is to stop, and so the
/// most a `LIKE` of constants takes while a plan is made.
pub(in crate::sql) const STEPS: u64 = 65_536;

/// A part of a pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::sql) enum Part {
    /// A character to match, by the collation.
    Literal(char),
    /// `_`: any one character.
    One,
    /// `%`: any characters, none included.
    Any,
}

/// The right side of a `LIKE`: the pattern read when the plan was made, a pattern and
/// an escape that were constants and read; or the two operands to read for each row.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) enum Pattern {
    Read(Vec<Part>),
    Operands {
        pattern: Box<Bound>,
        escape: Option<Box<Bound>>,
    },
}

impl Pattern {
    /// The pattern of a `LIKE` whose bound pattern and escape are these: read now if both
    /// are constants that are not NULL and the pattern reads; otherwise left as it is,
    /// to be read, or to fail, when a row reaches it. Nothing is raised here that a row
    /// would raise.
    pub(in crate::sql) fn of(pattern: Box<Bound>, escape: Option<Box<Bound>>) -> Pattern {
        let constant = |bound: &Bound| match bound {
            Bound::Const(Value::Text(s)) => Some(s.clone()),
            _ => None,
        };
        let read_now = match (constant(&pattern), escape.as_deref().map(constant)) {
            (Some(p), None) => read(&p, None).ok(),
            (Some(p), Some(Some(e))) => read(&p, Some(&e)).ok(),
            _ => None,
        };
        match read_now {
            Some(parts) => Pattern::Read(parts),
            None => Pattern::Operands { pattern, escape },
        }
    }
}

/// `pattern` read into its parts, with `escape` its escape character if given:
/// `Err` with the evaluation error's `what` for an escape that is not one character,
/// and for a pattern that ends in its escape.
pub(in crate::sql) fn read(pattern: &str, escape: Option<&str>) -> Result<Vec<Part>, &'static str> {
    let escape = match escape {
        None => None,
        Some(e) => {
            let mut chars = e.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) => Some(c),
                _ => return Err("a LIKE escape that is not one character"),
            }
        }
    };
    let mut parts = Vec::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        parts.push(match c {
            c if Some(c) == escape => match chars.next() {
                Some(next) => Part::Literal(next),
                None => return Err("a LIKE pattern that ends in its escape"),
            },
            '%' => Part::Any,
            '_' => Part::One,
            c => Part::Literal(c),
        });
    }
    Ok(parts)
}

/// The stem of a pattern: its literals before its first wildcard.
pub(in crate::sql) fn stem(parts: &[Part]) -> String {
    parts
        .iter()
        .map_while(|part| match part {
            Part::Literal(c) => Some(*c),
            Part::One | Part::Any => None,
        })
        .collect()
}

/// Whether `value` matches the pattern `parts`, a literal compared with a character of
/// the value in the collation named `collation`: two equal code points match without
/// the collation being asked. `Err` with the evaluation error's `what` if the set has no
/// collation of that name, and for a match that `stopped` ends.
fn matches(
    value: &str,
    parts: &[Part],
    collation: &str,
    collations: &Collations,
    stopped: impl Fn() -> bool,
) -> Result<bool, &'static str> {
    let value: Vec<char> = value.chars().collect();
    let equal = |p: char, v: char| -> Result<bool, &'static str> {
        if p == v {
            return Ok(true);
        }
        let (mut a, mut b) = ([0; 4], [0; 4]);
        let (a, b) = (&*p.encode_utf8(&mut a), &*v.encode_utf8(&mut b));
        match collations.compare_text(collation, a, b) {
            Some(o) => Ok(o == Ordering::Equal),
            None => Err("values that do not compare"),
        }
    };
    // `i` the place in the value, `p` in the pattern; `back`, after a `%`, the part
    // after it and the place in the value it now stands for.
    let (mut i, mut p) = (0, 0);
    let mut back: Option<(usize, usize)> = None;
    let mut steps = 0u64;
    while i < value.len() {
        steps += 1;
        if steps.is_multiple_of(STEPS) && stopped() {
            // Under a flag the statement's error is `Error::Stopped`, whatever this says: it
            // is read where a plan is made, of a `LIMIT` or a `DEFAULT`.
            return Err("a `LIKE` too long to evaluate while the statement is planned");
        }
        let step = match parts.get(p) {
            Some(Part::Any) => {
                back = Some((p + 1, i));
                p += 1;
                continue;
            }
            Some(Part::One) => true,
            Some(Part::Literal(c)) => equal(*c, value[i])?,
            None => false,
        };
        if step {
            i += 1;
            p += 1;
            continue;
        }
        // Go back to the last `%`, which now takes one more character.
        let Some((after, at)) = back else {
            return Ok(false);
        };
        p = after;
        i = at + 1;
        back = Some((after, at + 1));
    }
    Ok(parts[p..].iter().all(|part| *part == Part::Any))
}

/// What a `LIKE` gives for `value` and a pattern read into `parts`: `None` for a NULL
/// value, else whether it matches.
pub(in crate::sql) fn run(
    value: &Value,
    parts: &[Part],
    collation: &str,
    env: &Env<'_>,
    span: Span,
) -> Fails<Option<bool>> {
    let Some(value) = text(value, span)? else {
        return Ok(None);
    };
    match matches(value, parts, collation, env.collations, || {
        env.subqueries.stopped()
    }) {
        Ok(m) => Ok(Some(m)),
        Err(what) => Err(evaluation(what, span)),
    }
}

/// What a `LIKE` gives for `value`, `pattern` and `escape`, the pattern read now:
/// `None` if one of the three is NULL, before the pattern is read; an escape that is
/// not one character, or a pattern that ends in its escape, is an `Evaluation` error,
/// at `span`, the `LIKE`'s.
pub(in crate::sql) fn read_and_run(
    value: &Value,
    pattern: &Value,
    escape: Option<&Value>,
    collation: &str,
    env: &Env<'_>,
    span: Span,
) -> Fails<Option<bool>> {
    let (Some(_), Some(p)) = (text(value, span)?, text(pattern, span)?) else {
        return Ok(None);
    };
    let e = match escape {
        Some(escape) => match text(escape, span)? {
            Some(e) => Some(e),
            None => return Ok(None),
        },
        None => None,
    };
    let parts = read(p, e).map_err(|what| evaluation(what, span))?;
    run(value, &parts, collation, env, span)
}

/// The text of a TEXT value, `None` for NULL.
fn text(value: &Value, span: Span) -> Fails<Option<&str>> {
    match value {
        Value::Text(s) => Ok(Some(s)),
        Value::Null => Ok(None),
        _ => Err(evaluation("a value of the wrong type", span)),
    }
}

fn evaluation(what: &'static str, span: Span) -> Box<Error> {
    Box::new(Error::Evaluation { what, span })
}
