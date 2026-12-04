//! The scalar functions themselves (`docs/sql-functions-plan.md`, sections 4 and 6),
//! each a plain function of values that are not NULL: the evaluator gives NULL for a
//! NULL argument before it runs one. TEXT is counted in characters, Unicode scalar
//! values, and a BLOB in bytes; positions start at 1. "Exactly" is by code point,
//! whatever a column's collation.
//!
//! The binder lets through only values of the types a function takes, so an argument of
//! another type cannot reach here; should one, it is the error `a value of the wrong
//! type`, at the call, and nothing panics.

use std::borrow::Cow;

use sqlparse::Span;

use super::Fails;
use crate::model::tables::Value;
use crate::sql::Error;

/// The longest value a function gives, in bytes: 16 MiB. Past it a call is the
/// [`Error::Evaluation`] `a value too long`, whatever the function, an argument longer
/// than this given back as it is included (`docs/sql-functions-plan.md`, assumption
/// 10). Only `replace` and `concat` make a value longer than their arguments, and they
/// find it from the lengths before the value is made.
pub const MAX_TEXT: usize = 16 << 20;

/// Whether `value` is TEXT or a BLOB longer than [`MAX_TEXT`].
pub(super) fn too_long(value: &Value) -> bool {
    match value {
        Value::Text(s) => s.len() > MAX_TEXT,
        Value::Blob(b) => b.len() > MAX_TEXT,
        _ => false,
    }
}

fn evaluation(what: &'static str, span: Span) -> Box<Error> {
    Box::new(Error::Evaluation { what, span })
}

fn wrong_type(span: Span) -> Box<Error> {
    evaluation("a value of the wrong type", span)
}

/// The text of a TEXT value.
fn text(value: &Value, span: Span) -> Fails<&str> {
    match value {
        Value::Text(s) => Ok(s),
        _ => Err(wrong_type(span)),
    }
}

/// `length(x)`: the characters of TEXT, the bytes of a BLOB.
pub(super) fn length(x: &Value, span: Span) -> Fails<Value> {
    let n = match x {
        Value::Text(s) => s.chars().count(),
        Value::Blob(b) => b.len(),
        _ => return Err(wrong_type(span)),
    };
    Ok(Value::Integer(n as i64))
}

/// `lower(s)`: the ASCII letters in lower case, every other character as it is.
pub(super) fn lower(s: &Value, span: Span) -> Fails<Value> {
    Ok(Value::Text(text(s, span)?.to_ascii_lowercase()))
}

/// `upper(s)`: the ASCII letters in upper case, every other character as it is.
pub(super) fn upper(s: &Value, span: Span) -> Fails<Value> {
    Ok(Value::Text(text(s, span)?.to_ascii_uppercase()))
}

/// `substr(x, start[, count])`: the positions `p` of `x` with `start <= p < start +
/// count`, or to the end with no `count`, that exist; `x`'s type. A `count` below zero
/// is `a negative length`. The positions are worked out in `i128`, so nothing
/// overflows.
pub(super) fn substr(x: &Value, start: &Value, count: Option<&Value>, span: Span) -> Fails<Value> {
    let (Value::Integer(start), count) = (start, count) else {
        return Err(wrong_type(span));
    };
    let count = match count {
        None => None,
        Some(Value::Integer(n)) if *n < 0 => return Err(evaluation("a negative length", span)),
        Some(Value::Integer(n)) => Some(*n),
        Some(_) => return Err(wrong_type(span)),
    };
    // The positions from `from` up to, not including, `to`, among `1..=len`.
    let window = |len: usize| -> (usize, usize) {
        let start = i128::from(*start);
        let end = count.map_or(i128::MAX, |n| start + i128::from(n));
        let from = start.max(1);
        let to = end.min(len as i128 + 1);
        if to <= from {
            return (0, 0);
        }
        // Both within `1..=len + 1`, so they fit.
        ((from - 1) as usize, (to - 1) as usize)
    };
    Ok(match x {
        Value::Text(s) => {
            let (from, to) = window(s.chars().count());
            Value::Text(s.chars().skip(from).take(to - from).collect())
        }
        Value::Blob(b) => {
            let (from, to) = window(b.len());
            Value::Blob(b[from..to].to_vec())
        }
        _ => return Err(wrong_type(span)),
    })
}

/// `trim(s[, chars])` from the start if `start`, and from the end if `end`: every
/// character that is in `chars`, exactly, gone from those ends; with no `chars`, the
/// spaces (U+0020).
pub(super) fn trim(
    s: &Value,
    chars: Option<&Value>,
    start: bool,
    end: bool,
    span: Span,
) -> Fails<Value> {
    let s = text(s, span)?;
    let chars = match chars {
        Some(chars) => text(chars, span)?,
        None => " ",
    };
    // A long `chars` is searched sorted: asked of each character of a long `s` as it is, the
    // two would take the product of their lengths, hours that nothing stops.
    let mut sorted = Vec::new();
    if chars.len() > 64 {
        sorted.extend(chars.chars());
        sorted.sort_unstable();
    }
    let gone = |c: char| match sorted.is_empty() {
        true => chars.contains(c),
        false => sorted.binary_search(&c).is_ok(),
    };
    let mut out = s;
    if start {
        out = out.trim_start_matches(gone);
    }
    if end {
        out = out.trim_end_matches(gone);
    }
    Ok(Value::text(out))
}

/// `replace(s, from, to)`: each occurrence of `from`, exactly, from the left and not
/// overlapping, replaced by `to`; `s` for an empty `from`. A result longer than
/// [`MAX_TEXT`] is `a value too long`, found before it is made.
pub(super) fn replace(s: &Value, from: &Value, to: &Value, span: Span) -> Fails<Value> {
    let (s, from, to) = (text(s, span)?, text(from, span)?, text(to, span)?);
    if from.is_empty() {
        return Ok(Value::text(s));
    }
    let n = s.matches(from).count();
    let len = (s.len() - n * from.len()) as u128 + n as u128 * to.len() as u128;
    if len > MAX_TEXT as u128 {
        return Err(evaluation("a value too long", span));
    }
    Ok(Value::Text(s.replace(from, to)))
}

/// `instr(s, part)`: the position, in characters, of the first occurrence of `part`,
/// exactly; 0 if there is none, and 1 for an empty `part`.
pub(super) fn instr(s: &Value, part: &Value, span: Span) -> Fails<Value> {
    let (s, part) = (text(s, span)?, text(part, span)?);
    let position = match s.find(part) {
        Some(at) => s[..at].chars().count() as i64 + 1,
        None => 0,
    };
    Ok(Value::Integer(position))
}

/// `concat(a, b, ...)`: the arguments joined. A result longer than [`MAX_TEXT`] is `a
/// value too long`, found before it is made.
pub(super) fn concat(args: &[Cow<'_, Value>], span: Span) -> Fails<Value> {
    let mut texts = Vec::with_capacity(args.len());
    for a in args {
        texts.push(text(a, span)?);
    }
    let len: u128 = texts.iter().map(|t| t.len() as u128).sum();
    if len > MAX_TEXT as u128 {
        return Err(evaluation("a value too long", span));
    }
    Ok(Value::Text(texts.concat()))
}

/// `abs(n)`: `n`'s type. The smallest INTEGER is `integer overflow`; a REAL's sign is
/// cleared, a zero's and a NaN's too.
pub(super) fn abs(n: &Value, span: Span) -> Fails<Value> {
    Ok(match n {
        Value::Integer(i) => match i.checked_abs() {
            Some(a) => Value::Integer(a),
            None => return Err(evaluation("integer overflow", span)),
        },
        Value::Real(r) => Value::Real(r.abs()),
        _ => return Err(wrong_type(span)),
    })
}

/// `round(r)`, `floor(r)` and `ceil(r)`, by `f`: a REAL, a NaN and an infinity
/// themselves. `round` takes a half away from zero.
pub(super) fn round(r: &Value, f: fn(f64) -> f64, span: Span) -> Fails<Value> {
    match r {
        Value::Real(r) => Ok(Value::Real(f(*r))),
        _ => Err(wrong_type(span)),
    }
}

/// `mod(a, b)`: what `a / b` leaves, with the sign of `a`. A `b` of zero is `division
/// by zero`; the smallest INTEGER and -1 leave 0, though their division overflows.
pub(super) fn modulo(a: &Value, b: &Value, span: Span) -> Fails<Value> {
    let (Value::Integer(a), Value::Integer(b)) = (a, b) else {
        return Err(wrong_type(span));
    };
    if *b == 0 {
        return Err(evaluation("division by zero", span));
    }
    Ok(Value::Integer(a.wrapping_rem(*b)))
}
