//! `CAST` (`docs/sql-expressions-plan.md`, section 8): which casts are type errors,
//! refused when the plan is made, and the value of each other cast, which can fail
//! when a row reaches it.
//!
//! | From | To INTEGER | To REAL | To TEXT | To BLOB | To BOOLEAN |
//! | --- | --- | --- | --- | --- | --- |
//! | INTEGER | Itself | The nearest REAL | Its digits | Type error | Zero is false |
//! | REAL | The fraction dropped, toward zero; NaN, an infinity or out of range an error | Itself | Rust's shortest text (`1.0`, `1e300`, `NaN`, `inf`) | Type error | Zero of either sign is false |
//! | TEXT | An optional sign and digits, the whole text, inside `i64` | An optional sign and a number as the dialect writes one, the whole text, finite | Itself | Its UTF-8 bytes | `true` or `false` in any ASCII case |
//! | BLOB | Type error | Type error | Its bytes if UTF-8 | Itself | Type error |
//! | BOOLEAN | 1 or 0 | Type error | `true` or `false` | Type error | Itself |
//!
//! A cast of NULL is NULL. Anything else that does not convert is an error.

use sqlparse::Span;

use crate::model::tables::{Type, Value};
use crate::sql::Error;

/// Refuses a cast of a value of `from` (`None` for an untyped NULL) to `to` that the
/// table makes a type error: the `what` of the error.
pub(in crate::sql) fn check(from: Option<Type>, to: Type) -> Result<(), &'static str> {
    let Some(from) = from else {
        return Ok(());
    };
    Err(match (from, to) {
        (Type::Integer, Type::Blob) => "a cast of INTEGER to BLOB",
        (Type::Real, Type::Blob) => "a cast of REAL to BLOB",
        (Type::Blob, Type::Integer) => "a cast of BLOB to INTEGER",
        (Type::Blob, Type::Real) => "a cast of BLOB to REAL",
        (Type::Blob, Type::Boolean) => "a cast of BLOB to BOOLEAN",
        (Type::Boolean, Type::Real) => "a cast of BOOLEAN to REAL",
        (Type::Boolean, Type::Blob) => "a cast of BOOLEAN to BLOB",
        _ => return Ok(()),
    })
}

/// `value` cast to `to`, a cast [`check`] lets through; an error at `span`, the
/// cast's, for a value that does not convert.
pub(in crate::sql) fn value(value: &Value, to: Type, span: Span) -> Result<Value, Error> {
    let fails = |what| Error::Evaluation { what, span };
    Ok(match (value, to) {
        (Value::Null, _) => Value::Null,
        (Value::Integer(i), Type::Integer) => Value::Integer(*i),
        (Value::Integer(i), Type::Real) => Value::Real(*i as f64),
        (Value::Integer(i), Type::Text) => Value::Text(i.to_string()),
        (Value::Integer(i), Type::Boolean) => Value::Boolean(*i != 0),
        (Value::Real(r), Type::Integer) => {
            Value::Integer(real_to_integer(*r).ok_or(fails("a REAL outside the range of INTEGER"))?)
        }
        (Value::Real(r), Type::Real) => Value::Real(*r),
        (Value::Real(r), Type::Text) => Value::Text(real_text(*r)),
        (Value::Real(r), Type::Boolean) => Value::Boolean(*r != 0.0),
        (Value::Text(t), Type::Integer) => Value::Integer(
            t.parse()
                .map_err(|_| fails("text that is not an INTEGER"))?,
        ),
        (Value::Text(t), Type::Real) => {
            Value::Real(text_to_real(t).ok_or(fails("text that is not a REAL"))?)
        }
        (Value::Text(t), Type::Text) => Value::Text(t.clone()),
        (Value::Text(t), Type::Blob) => Value::Blob(t.as_bytes().to_vec()),
        (Value::Text(t), Type::Boolean) => {
            if t.eq_ignore_ascii_case("true") {
                Value::Boolean(true)
            } else if t.eq_ignore_ascii_case("false") {
                Value::Boolean(false)
            } else {
                return Err(fails("text that is not a BOOLEAN"));
            }
        }
        (Value::Blob(b), Type::Text) => Value::Text(
            String::from_utf8(b.clone()).map_err(|_| fails("a BLOB that is not UTF-8"))?,
        ),
        (Value::Blob(b), Type::Blob) => Value::Blob(b.clone()),
        (Value::Boolean(b), Type::Integer) => Value::Integer(i64::from(*b)),
        (Value::Boolean(b), Type::Text) => Value::text(if *b { "true" } else { "false" }),
        (Value::Boolean(b), Type::Boolean) => Value::Boolean(*b),
        // The type errors, which the binder refuses.
        _ => return Err(fails("a cast between types that do not convert")),
    })
}

/// `r` with its fraction dropped, toward zero, if that is inside `i64`.
fn real_to_integer(r: f64) -> Option<i64> {
    // 2^63, exactly.
    const TWO_63: f64 = 9_223_372_036_854_775_808.0;
    let whole = r.trunc();
    // NaN fails both tests, and so is refused.
    if (-TWO_63..TWO_63).contains(&whole) {
        // A whole number in [-2^63, 2^63), so exactly an `i64`.
        Some(whole as i64)
    } else {
        None
    }
}

/// A REAL as TEXT: the shortest text that reads back as the same REAL (Rust's `{:?}`,
/// always with a point or an exponent), and `NaN`, `inf` or `-inf`.
pub(in crate::sql) fn real_text(r: f64) -> String {
    if r.is_nan() {
        return "NaN".to_string();
    }
    format!("{r:?}")
}

/// TEXT as a REAL: an optional sign, then digits, or digits, a point and digits, then
/// an optional exponent (`e` or `E`, an optional sign, digits): the whole text, and
/// finite. A value too small is the nearest, zero.
fn text_to_real(text: &str) -> Option<f64> {
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    fn signed(t: &str) -> &str {
        t.strip_prefix(['+', '-']).unwrap_or(t)
    }
    let body = signed(text);
    let (mantissa, exponent) = match body.split_once(['e', 'E']) {
        Some((m, e)) => (m, Some(e)),
        None => (body, None),
    };
    let mantissa_ok = match mantissa.split_once('.') {
        Some((whole, fraction)) => digits(whole) && digits(fraction),
        None => digits(mantissa),
    };
    if !mantissa_ok || !exponent.is_none_or(|e| digits(signed(e))) {
        return None;
    }
    let r: f64 = text.parse().ok()?;
    r.is_finite().then_some(r)
}
