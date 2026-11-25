//! Random expressions (`docs/sql-expressions-plan.md`, section 15, `model`): typed
//! expressions over a small table of every type, with NULLs, the REAL edge values and
//! both collations, checked two ways.
//!
//! - **A reference evaluator, written apart** from the layer's, from the plan's
//!   sections 5 to 9: the same rows, or the same error at the same span. It compares
//!   an INTEGER with a REAL by the REAL's exact binary value in `i128`, does INTEGER
//!   arithmetic in `i128`, and reads text by its characters.
//! - **The partition check**: for a random BOOLEAN `e`, the rows of `WHERE e`, of
//!   `WHERE NOT e` and of `WHERE e IS NULL` are each row of the table exactly once, or
//!   all three queries fail.
//!
//! The expressions are well typed and their collations agree, so the errors are those
//! of evaluation. Every compound form is written in parentheses, which widen its span:
//! the spans the reference reports are those. The generator and the reference are
//! `oracle`'s too, which runs them on a table with indexes.

use std::cmp::Ordering;

use super::support::{Sim, setup_tables};
use crate::model::tables::{Tx, Type, Value};
use crate::sql::{self, Error, Params};
use crate::test_support::Rng;

/// The table's columns, in order: `id` first, then one of each type, TEXT twice.
pub(super) const COLUMNS: [(&str, Type, Option<&str>); 7] = [
    ("id", Type::Integer, None),
    ("i", Type::Integer, None),
    ("r", Type::Real, None),
    ("t", Type::Text, Some("binary")),
    ("n", Type::Text, Some("nocase")),
    ("b", Type::Blob, None),
    ("o", Type::Boolean, None),
];

/// An expression of the test's own, and its span once written.
#[derive(Debug, Clone)]
pub(super) struct E {
    kind: K,
    span: (usize, usize),
}

#[derive(Debug, Clone)]
pub(super) enum K {
    Lit(Value),
    Col(usize),
    Not(Box<E>),
    Neg(Box<E>),
    /// `AND` if true, else `OR`.
    Logic(bool, Vec<E>),
    Cmp(&'static str, Box<E>, Box<E>),
    IsNull(Box<E>, bool),
    /// The operand, `TRUE` or `FALSE`, and whether `NOT` is written.
    IsBool(Box<E>, bool, bool),
    Between(Box<E>, Box<E>, Box<E>, bool),
    In(Box<E>, Vec<E>, bool),
    Arith(char, Box<E>, Box<E>),
    Cast(Box<E>, Type),
    Collate(Box<E>, &'static str),
}

pub(super) fn e(kind: K) -> E {
    E { kind, span: (0, 0) }
}

impl E {
    /// Whether it is an INTEGER literal, which `ORDER BY` takes for a column's position.
    pub(super) fn is_integer_literal(&self) -> bool {
        matches!(self.kind, K::Lit(Value::Integer(_)))
    }
}

/// Where a TEXT operand's collation comes from, as the reference sees it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Origin {
    None,
    Column(&'static str),
    Written(&'static str),
}

fn origin(x: &E) -> Origin {
    match &x.kind {
        K::Collate(_, name) => Origin::Written(name),
        K::Col(c) => match COLUMNS[*c].2 {
            Some(name) => Origin::Column(name),
            None => Origin::None,
        },
        _ => Origin::None,
    }
}

/// The collation of a comparison of `a` and `b`, by the rule.
fn collation(a: &E, b: &E) -> &'static str {
    match (origin(a), origin(b)) {
        (Origin::Written(w), _) | (_, Origin::Written(w)) => w,
        (Origin::Column(c), _) | (_, Origin::Column(c)) => c,
        _ => "binary",
    }
}

/// The collation a sort key of `x` is compared by: the rule with one operand.
pub(super) fn key_collation(x: &E) -> &'static str {
    collation(x, x)
}

/// Makes `b` agree with `a` on its collation, by a `COLLATE`, if the two would
/// conflict.
fn agree(a: &E, b: E) -> E {
    let conflict = match (origin(a), origin(&b)) {
        (Origin::Written(x), Origin::Written(y)) | (Origin::Column(x), Origin::Column(y)) => x != y,
        _ => false,
    };
    if conflict {
        e(K::Collate(Box::new(b), collation(a, a)))
    } else {
        b
    }
}

pub(super) struct Gen<'a> {
    pub(super) rng: &'a mut Rng,
}

impl Gen<'_> {
    pub(super) fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.rng.below(items.len() as u64) as usize]
    }

    pub(super) fn literal(&mut self, ty: Type) -> Value {
        match ty {
            Type::Integer => Value::Integer(self.pick(&[
                0,
                1,
                -1,
                2,
                7,
                -7,
                3,
                i64::MAX,
                i64::MIN,
                4_611_686_018_427_387_904,
                9_007_199_254_740_993,
            ])),
            Type::Real => Value::Real(self.pick(&[
                0.0,
                -0.0,
                1.5,
                -2.5,
                0.5,
                1e300,
                9_007_199_254_740_992.0,
                -9_223_372_036_854_775_808.0,
            ])),
            Type::Text => Value::text(self.pick(&[
                "", "a", "A", "b", "B", "ab", "12", "-3", "1.5", "true", "FALSE", " 1", "1e999",
                "x'y", "é",
            ])),
            Type::Blob => Value::blob(self.pick(&[&b""[..], b"a", &[0xff], b"ab", &[0]])),
            Type::Boolean => Value::Boolean(self.rng.one_in(2)),
        }
    }

    /// An expression of type `ty`, or now and then an untyped NULL.
    pub(super) fn of(&mut self, ty: Type, depth: u32) -> E {
        if self.rng.one_in(12) {
            return e(K::Lit(Value::Null));
        }
        if depth == 0 || self.rng.one_in(4) {
            return self.leaf(ty);
        }
        let d = depth - 1;
        match ty {
            Type::Boolean => match self.rng.below(10) {
                0 => e(K::Not(Box::new(self.of(Type::Boolean, d)))),
                1 => {
                    let n = 2 + self.rng.below(3);
                    let list = (0..n).map(|_| self.of(Type::Boolean, d)).collect();
                    e(K::Logic(self.rng.one_in(2), list))
                }
                2 | 3 => {
                    let (a, b) = self.comparable(d);
                    let op = self.pick(&["=", "<>", "<", "<=", ">", ">="]);
                    e(K::Cmp(op, Box::new(a), Box::new(b)))
                }
                4 => {
                    let ty = self.any_type();
                    e(K::IsNull(Box::new(self.of(ty, d)), self.rng.one_in(2)))
                }
                5 => e(K::IsBool(
                    Box::new(self.of(Type::Boolean, d)),
                    self.rng.one_in(2),
                    self.rng.one_in(2),
                )),
                6 => {
                    let (x, low) = self.comparable(d);
                    let high = self.like(&x, d);
                    e(K::Between(
                        Box::new(x),
                        Box::new(low),
                        Box::new(high),
                        self.rng.one_in(2),
                    ))
                }
                7 => {
                    let (x, first) = self.comparable(d);
                    let mut list = vec![first];
                    for _ in 0..self.rng.below(3) {
                        list.push(self.like(&x, d));
                    }
                    if self.rng.one_in(6) {
                        list.clear();
                    }
                    e(K::In(Box::new(x), list, self.rng.one_in(2)))
                }
                _ => {
                    let from = self.pick(&[Type::Integer, Type::Real, Type::Text, Type::Boolean]);
                    e(K::Cast(Box::new(self.of(from, d)), Type::Boolean))
                }
            },
            Type::Integer => match self.rng.below(4) {
                0 => e(K::Neg(Box::new(self.of(Type::Integer, d)))),
                1 | 2 => e(K::Arith(
                    self.pick(&['+', '-', '*', '/']),
                    Box::new(self.of(Type::Integer, d)),
                    Box::new(self.of(Type::Integer, d)),
                )),
                _ => {
                    let from = self.pick(&[Type::Real, Type::Text, Type::Boolean, Type::Integer]);
                    e(K::Cast(Box::new(self.of(from, d)), Type::Integer))
                }
            },
            Type::Real => match self.rng.below(4) {
                0 => e(K::Neg(Box::new(self.of(Type::Real, d)))),
                1 | 2 => {
                    let (l, r) = self.pick(&[
                        (Type::Real, Type::Real),
                        (Type::Integer, Type::Real),
                        (Type::Real, Type::Integer),
                    ]);
                    e(K::Arith(
                        self.pick(&['+', '-', '*', '/']),
                        Box::new(self.of(l, d)),
                        Box::new(self.of(r, d)),
                    ))
                }
                _ => {
                    let from = self.pick(&[Type::Integer, Type::Text, Type::Real]);
                    e(K::Cast(Box::new(self.of(from, d)), Type::Real))
                }
            },
            Type::Text => match self.rng.below(3) {
                0 => e(K::Collate(
                    Box::new(self.of(Type::Text, d)),
                    self.pick(&["binary", "nocase"]),
                )),
                _ => {
                    let from = self.any_type();
                    e(K::Cast(Box::new(self.of(from, d)), Type::Text))
                }
            },
            Type::Blob => {
                let from = self.pick(&[Type::Text, Type::Blob]);
                e(K::Cast(Box::new(self.of(from, d)), Type::Blob))
            }
        }
    }

    fn leaf(&mut self, ty: Type) -> E {
        if self.rng.one_in(2) {
            return e(K::Lit(self.literal(ty)));
        }
        let columns: Vec<usize> = (1..COLUMNS.len()).filter(|&c| COLUMNS[c].1 == ty).collect();
        e(K::Col(self.pick(&columns)))
    }

    /// An expression of type `ty` exactly, or an untyped NULL, as a stored value takes:
    /// [`of`](Self::of) can give the other number type, as `7 + NULL` for a REAL.
    pub(super) fn stored(&mut self, ty: Type, depth: u32) -> E {
        loop {
            let x = self.of(ty, depth);
            if type_of(&x).is_none_or(|t| t == ty) {
                return x;
            }
        }
    }

    pub(super) fn any_type(&mut self) -> Type {
        self.pick(&[
            Type::Integer,
            Type::Real,
            Type::Text,
            Type::Blob,
            Type::Boolean,
        ])
    }

    /// Two operands a comparison takes: one type, or an INTEGER and a REAL; their
    /// collations made to agree.
    fn comparable(&mut self, d: u32) -> (E, E) {
        let (a, b) = match self.rng.below(7) {
            0 => (Type::Integer, Type::Real),
            1 => (Type::Real, Type::Integer),
            _ => {
                let ty = self.any_type();
                (ty, ty)
            }
        };
        let x = self.of(a, d);
        let y = self.of(b, d);
        let y = agree(&x, y);
        (x, y)
    }

    /// Another operand that compares with `x`.
    fn like(&mut self, x: &E, d: u32) -> E {
        let ty = match type_of(x) {
            Some(Type::Integer | Type::Real) => self.pick(&[Type::Integer, Type::Real]),
            Some(ty) => ty,
            None => self.any_type(),
        };
        let y = self.of(ty, d);
        agree(x, y)
    }
}

/// The type the test gave `x`, `None` for an untyped NULL, by the plan's table.
pub(super) fn type_of(x: &E) -> Option<Type> {
    match &x.kind {
        K::Lit(v) => v.type_of(),
        K::Col(c) => Some(COLUMNS[*c].1),
        K::Neg(a) => type_of(a),
        K::Arith(_, a, b) => match (type_of(a), type_of(b)) {
            (Some(Type::Real), _) | (_, Some(Type::Real)) => Some(Type::Real),
            (Some(t), _) | (_, Some(t)) => Some(t),
            _ => None,
        },
        K::Cast(_, to) => Some(*to),
        K::Collate(..) => Some(Type::Text),
        _ => Some(Type::Boolean),
    }
}

// Writing.

pub(super) fn write(x: &mut E, out: &mut String) {
    let start = out.len();
    match &mut x.kind {
        K::Lit(v) => out.push_str(&literal_text(v)),
        K::Col(c) => out.push_str(COLUMNS[*c].0),
        K::Not(a) => {
            out.push_str("(NOT ");
            write(a, out);
            out.push(')');
        }
        K::Neg(a) => {
            out.push_str("(- ");
            write(a, out);
            out.push(')');
        }
        K::Logic(and, list) => {
            out.push('(');
            for (k, a) in list.iter_mut().enumerate() {
                if k > 0 {
                    out.push_str(if *and { " AND " } else { " OR " });
                }
                write(a, out);
            }
            out.push(')');
        }
        K::Cmp(op, a, b) => {
            out.push('(');
            write(a, out);
            out.push_str(&format!(" {op} "));
            write(b, out);
            out.push(')');
        }
        K::IsNull(a, negated) => {
            out.push('(');
            write(a, out);
            out.push_str(if *negated {
                " IS NOT NULL)"
            } else {
                " IS NULL)"
            });
        }
        K::IsBool(a, value, negated) => {
            out.push('(');
            write(a, out);
            out.push_str(if *negated { " IS NOT " } else { " IS " });
            out.push_str(if *value { "TRUE)" } else { "FALSE)" });
        }
        K::Between(a, low, high, negated) => {
            out.push('(');
            write(a, out);
            out.push_str(if *negated {
                " NOT BETWEEN "
            } else {
                " BETWEEN "
            });
            write(low, out);
            out.push_str(" AND ");
            write(high, out);
            out.push(')');
        }
        K::In(a, list, negated) => {
            out.push('(');
            write(a, out);
            out.push_str(if *negated { " NOT IN (" } else { " IN (" });
            for (k, y) in list.iter_mut().enumerate() {
                if k > 0 {
                    out.push_str(", ");
                }
                write(y, out);
            }
            out.push_str("))");
        }
        K::Arith(op, a, b) => {
            out.push('(');
            write(a, out);
            out.push_str(&format!(" {op} "));
            write(b, out);
            out.push(')');
        }
        K::Cast(a, to) => {
            out.push_str("CAST(");
            write(a, out);
            out.push_str(&format!(" AS {})", type_name(*to)));
        }
        K::Collate(a, name) => {
            out.push('(');
            write(a, out);
            out.push_str(&format!(" COLLATE {name})"));
        }
    }
    x.span = (start, out.len());
}

fn literal_text(v: &Value) -> String {
    match v {
        Value::Null => "NULL".into(),
        Value::Integer(i) => i.to_string(),
        Value::Real(r) => format!("{r:?}"),
        Value::Boolean(b) => if *b { "TRUE" } else { "FALSE" }.into(),
        Value::Text(t) => format!("'{}'", t.replace('\'', "''")),
        Value::Blob(b) => {
            let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
            format!("x'{hex}'")
        }
    }
}

fn type_name(ty: Type) -> &'static str {
    match ty {
        Type::Integer => "INTEGER",
        Type::Real => "REAL",
        Type::Text => "TEXT",
        Type::Blob => "BLOB",
        Type::Boolean => "BOOLEAN",
    }
}

// The reference evaluator.

/// An evaluation error's `what` and span.
pub(super) type Failure = (&'static str, (usize, usize));

/// A value, or an evaluation error.
type R = Result<Value, Failure>;

/// The rows of a query, or an evaluation error.
pub(super) type Rows = Result<Vec<Vec<Value>>, Failure>;

pub(super) fn truth(v: &Value) -> Option<bool> {
    match v {
        Value::Boolean(b) => Some(*b),
        Value::Null => None,
        other => panic!("not a truth value: {other:?}"),
    }
}

fn from_truth(t: Option<bool>) -> Value {
    t.map_or(Value::Null, Value::Boolean)
}

pub(super) fn eval(x: &E, row: &[Value]) -> R {
    let fail = |what| Err((what, x.span));
    Ok(match &x.kind {
        K::Lit(v) => v.clone(),
        K::Col(c) => row[*c].clone(),
        K::Collate(a, _) => eval(a, row)?,
        K::Not(a) => from_truth(truth(&eval(a, row)?).map(|b| !b)),
        K::Neg(a) => match eval(a, row)? {
            Value::Integer(i) if i == i64::MIN => return fail("integer overflow"),
            Value::Integer(i) => Value::Integer(-i),
            Value::Real(r) => Value::Real(-r),
            other => other,
        },
        K::Logic(and, list) => {
            let mut unknown = false;
            for a in list {
                match truth(&eval(a, row)?) {
                    Some(b) if b != *and => return Ok(Value::Boolean(b)),
                    Some(_) => {}
                    None => unknown = true,
                }
            }
            if unknown {
                Value::Null
            } else {
                Value::Boolean(*and)
            }
        }
        K::Cmp(op, a, b) => {
            let (va, vb) = (eval(a, row)?, eval(b, row)?);
            from_truth(order(&va, &vb, collation(a, b)).map(|o| holds(op, o)))
        }
        K::IsNull(a, negated) => Value::Boolean(eval(a, row)?.is_null() != *negated),
        K::IsBool(a, value, negated) => {
            Value::Boolean((truth(&eval(a, row)?) == Some(*value)) != *negated)
        }
        K::Between(a, low, high, negated) => {
            let va = eval(a, row)?;
            let vl = eval(low, row)?;
            let above = order(&va, &vl, collation(a, low)).map(|o| o != Ordering::Less);
            let within = if above == Some(false) {
                Some(false)
            } else {
                let vh = eval(high, row)?;
                let below = order(&va, &vh, collation(a, high)).map(|o| o != Ordering::Greater);
                match (above, below) {
                    (Some(true), Some(true)) => Some(true),
                    (_, Some(false)) => Some(false),
                    _ => None,
                }
            };
            from_truth(within.map(|w| w != *negated))
        }
        K::In(a, list, negated) => {
            if list.is_empty() {
                return Ok(Value::Boolean(*negated));
            }
            let va = eval(a, row)?;
            if va.is_null() {
                return Ok(Value::Null);
            }
            let mut unknown = false;
            for y in list {
                let vy = eval(y, row)?;
                match order(&va, &vy, collation(a, y)) {
                    Some(Ordering::Equal) => return Ok(Value::Boolean(!*negated)),
                    Some(_) => {}
                    None => unknown = true,
                }
            }
            if unknown {
                Value::Null
            } else {
                Value::Boolean(*negated)
            }
        }
        K::Arith(op, a, b) => {
            let (va, vb) = (eval(a, row)?, eval(b, row)?);
            match (va, vb) {
                (Value::Null, _) | (_, Value::Null) => Value::Null,
                (Value::Integer(p), Value::Integer(q)) => {
                    let (p, q) = (i128::from(p), i128::from(q));
                    let result = match op {
                        '+' => p + q,
                        '-' => p - q,
                        '*' => p * q,
                        _ if q == 0 => return fail("division by zero"),
                        _ => p / q,
                    };
                    match i64::try_from(result) {
                        Ok(v) => Value::Integer(v),
                        Err(_) => return fail("integer overflow"),
                    }
                }
                (p, q) => {
                    let p = as_real(&p);
                    let q = as_real(&q);
                    Value::Real(match op {
                        '+' => p + q,
                        '-' => p - q,
                        '*' => p * q,
                        _ => p / q,
                    })
                }
            }
        }
        K::Cast(a, to) => match cast(eval(a, row)?, *to) {
            Ok(v) => v,
            Err(what) => return fail(what),
        },
    })
}

fn as_real(v: &Value) -> f64 {
    match v {
        Value::Real(r) => *r,
        Value::Integer(i) => *i as f64,
        other => panic!("not a number: {other:?}"),
    }
}

fn holds(op: &str, o: Ordering) -> bool {
    match op {
        "=" => o.is_eq(),
        "<>" => o.is_ne(),
        "<" => o.is_lt(),
        "<=" => o.is_le(),
        ">" => o.is_gt(),
        _ => o.is_ge(),
    }
}

/// How two values compare, `None` with a NULL.
fn order(a: &Value, b: &Value, collation: &str) -> Option<Ordering> {
    Some(match (a, b) {
        (Value::Null, _) | (_, Value::Null) => return None,
        (Value::Integer(p), Value::Integer(q)) => p.cmp(q),
        (Value::Real(p), Value::Real(q)) => p.total_cmp(q),
        (Value::Integer(p), Value::Real(q)) => exact(*p, *q),
        (Value::Real(p), Value::Integer(q)) => exact(*q, *p).reverse(),
        (Value::Boolean(p), Value::Boolean(q)) => p.cmp(q),
        (Value::Blob(p), Value::Blob(q)) => p.cmp(q),
        (Value::Text(p), Value::Text(q)) if collation == "nocase" => p
            .bytes()
            .map(|c| c.to_ascii_lowercase())
            .cmp(q.bytes().map(|c| c.to_ascii_lowercase())),
        (Value::Text(p), Value::Text(q)) => p.as_bytes().cmp(q.as_bytes()),
        (a, b) => panic!("values of two types: {a:?} {b:?}"),
    })
}

/// The INTEGER `i` against the REAL `r`, by `r`'s exact binary value: `r` is
/// `m * 2^e`, compared with `i` in `i128` where that holds it, else by magnitude.
fn exact(i: i64, r: f64) -> Ordering {
    if r.is_nan() {
        return if r.is_sign_negative() {
            Ordering::Greater
        } else {
            Ordering::Less
        };
    }
    if r.is_infinite() {
        return if r > 0.0 {
            Ordering::Less
        } else {
            Ordering::Greater
        };
    }
    if r == 0.0 {
        return match i.cmp(&0) {
            Ordering::Equal if r.is_sign_negative() => Ordering::Greater,
            other => other,
        };
    }
    let bits = r.to_bits();
    let biased = ((bits >> 52) & 0x7ff) as i32;
    let fraction = bits & ((1 << 52) - 1);
    let (m, e) = if biased == 0 {
        (fraction, -1074)
    } else {
        (fraction | (1 << 52), biased - 1075)
    };
    let m = if r < 0.0 { -(m as i128) } else { m as i128 };
    let i = i128::from(i);
    if e >= 0 {
        if e >= 64 {
            // |r| is at least 2^64, past every INTEGER.
            return if r > 0.0 {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }
        i.cmp(&(m << e))
    } else if -e <= 63 {
        (i << -e).cmp(&m)
    } else {
        // |r| is below 1 and not zero.
        match i.cmp(&0) {
            Ordering::Equal if r > 0.0 => Ordering::Less,
            Ordering::Equal => Ordering::Greater,
            other => other,
        }
    }
}

/// Section 8's table, read character by character.
fn cast(v: Value, to: Type) -> Result<Value, &'static str> {
    Ok(match (v, to) {
        (Value::Null, _) => Value::Null,
        (Value::Integer(i), Type::Integer) => Value::Integer(i),
        (Value::Integer(i), Type::Real) => Value::Real(i as f64),
        (Value::Integer(i), Type::Text) => Value::Text(format!("{i}")),
        (Value::Integer(i), Type::Boolean) => Value::Boolean(i != 0),
        (Value::Real(r), Type::Integer) => {
            let t = r.trunc();
            const TWO_63: f64 = 9_223_372_036_854_775_808.0;
            if t.is_nan() || !(-TWO_63..TWO_63).contains(&t) {
                return Err("a REAL outside the range of INTEGER");
            }
            Value::Integer(t as i64)
        }
        (Value::Real(r), Type::Real) => Value::Real(r),
        (Value::Real(r), Type::Text) => Value::Text(if r.is_nan() {
            "NaN".into()
        } else {
            format!("{r:?}")
        }),
        (Value::Real(r), Type::Boolean) => Value::Boolean(!(r == 0.0)),
        (Value::Text(t), Type::Integer) => {
            Value::Integer(text_integer(&t).ok_or("text that is not an INTEGER")?)
        }
        (Value::Text(t), Type::Real) => {
            Value::Real(text_real(&t).ok_or("text that is not a REAL")?)
        }
        (Value::Text(t), Type::Text) => Value::Text(t),
        (Value::Text(t), Type::Blob) => Value::Blob(t.into_bytes()),
        (Value::Text(t), Type::Boolean) => match t.to_ascii_lowercase().as_str() {
            "true" => Value::Boolean(true),
            "false" => Value::Boolean(false),
            _ => return Err("text that is not a BOOLEAN"),
        },
        (Value::Blob(b), Type::Text) => {
            Value::Text(String::from_utf8(b).map_err(|_| "a BLOB that is not UTF-8")?)
        }
        (Value::Blob(b), Type::Blob) => Value::Blob(b),
        (Value::Boolean(b), Type::Integer) => Value::Integer(if b { 1 } else { 0 }),
        (Value::Boolean(b), Type::Text) => Value::text(if b { "true" } else { "false" }),
        (Value::Boolean(b), Type::Boolean) => Value::Boolean(b),
        (v, to) => panic!("a type error the generator made: {v:?} to {to:?}"),
    })
}

/// An optional sign and digits, the whole text, inside `i64`.
fn text_integer(t: &str) -> Option<i64> {
    let mut chars = t.chars().peekable();
    let negative = match chars.peek() {
        Some('-') => {
            chars.next();
            true
        }
        Some('+') => {
            chars.next();
            false
        }
        _ => false,
    };
    let mut n: i128 = 0;
    let mut digits = 0;
    for c in chars {
        let d = c.to_digit(10)? as i128;
        if !c.is_ascii_digit() {
            return None;
        }
        n = n * 10 + d;
        digits += 1;
        if n > 1 << 63 {
            return None;
        }
    }
    if digits == 0 {
        return None;
    }
    i64::try_from(if negative { -n } else { n }).ok()
}

/// An optional sign, digits, an optional point and digits, an optional exponent;
/// finite.
fn text_real(t: &str) -> Option<f64> {
    // States: 0 start, 1 after a sign, 2 in the whole digits, 3 after the point, 4 in
    // the fraction, 5 after `e`, 6 after its sign, 7 in its digits.
    let mut state = 0;
    for c in t.chars() {
        state = match (state, c) {
            (0, '+' | '-') => 1,
            (0..=2, '0'..='9') => 2,
            (2, '.') => 3,
            (3 | 4, '0'..='9') => 4,
            (2 | 4, 'e' | 'E') => 5,
            (5, '+' | '-') => 6,
            (5..=7, '0'..='9') => 7,
            _ => return None,
        };
    }
    if !matches!(state, 2 | 4 | 7) {
        return None;
    }
    let r: f64 = t.parse().ok()?;
    r.is_finite().then_some(r)
}

// The table and the checks.

pub(super) fn rows(rng: &mut Rng, n: i64) -> Vec<Vec<Value>> {
    let mut g = Gen { rng };
    (0..n)
        .map(|id| {
            let mut row = vec![Value::Integer(id)];
            for (_, ty, _) in &COLUMNS[1..] {
                let v = if g.rng.one_in(6) {
                    Value::Null
                } else if *ty == Type::Real && g.rng.one_in(3) {
                    Value::Real(g.pick(&[
                        f64::NAN,
                        -f64::NAN,
                        f64::INFINITY,
                        f64::NEG_INFINITY,
                        -0.0,
                        0.0,
                    ]))
                } else {
                    g.literal(*ty)
                };
                row.push(v);
            }
            row
        })
        .collect()
}

/// What the layer gives for `text`: its rows, or an evaluation error's `what` and
/// span. Any other error fails the test.
fn layer(tx: &mut Tx<Sim>, text: &str) -> Rows {
    let prepared = sql::prepare(text).unwrap_or_else(|err| panic!("{text}: {err}"));
    match sql::execute(tx, &prepared, &Params::new()) {
        Ok(result) => Ok(result.rows().to_vec()),
        Err(Error::Evaluation { what, span }) => Err((what, (span.start, span.end))),
        Err(err) => panic!("{text}: {err:?}"),
    }
}

/// What the reference gives for `SELECT id, outputs FROM m WHERE filter`.
pub(super) fn reference(rows: &[Vec<Value>], filter: &E, outputs: &[E]) -> Rows {
    let mut out = Vec::new();
    for row in rows {
        if truth(&eval(filter, row)?) != Some(true) {
            continue;
        }
        let mut made = vec![row[0].clone()];
        for o in outputs {
            made.push(eval(o, row)?);
        }
        out.push(made);
    }
    Ok(out)
}

fn setup(tx: &mut Tx<Sim>, rows: &[Vec<Value>]) {
    let columns: Vec<String> = COLUMNS
        .iter()
        .map(|(name, ty, collation)| match collation {
            Some(c) => format!("{name} {} COLLATE {c}", type_name(*ty)),
            None => format!("{name} {}", type_name(*ty)),
        })
        .collect();
    let create = format!("CREATE TABLE m ({})", columns.join(", "));
    sql::execute(tx, &sql::prepare(&create).unwrap(), &Params::new()).unwrap();
    let table = tx.table("m").unwrap().unwrap();
    for row in rows {
        tx.insert(&table, row).unwrap();
    }
}

#[test]
fn the_layer_agrees_with_a_reference() {
    let (_c, _magoi, db) = setup_tables("sql_model_reference");
    let mut rng = Rng::new(101);
    let mut tx = db.begin().unwrap();
    let rows = rows(&mut rng, 14);
    setup(&mut tx, &rows);
    let (mut failed, mut kept) = (0, 0);
    for _ in 0..600 {
        let mut g = Gen { rng: &mut rng };
        let mut filter = g.of(Type::Boolean, 4);
        let n = 1 + g.rng.below(3);
        let mut outputs: Vec<E> = (0..n)
            .map(|_| {
                let ty = g.any_type();
                g.of(ty, 3)
            })
            .collect();
        let mut text = String::from("SELECT id, ");
        for (k, o) in outputs.iter_mut().enumerate() {
            if k > 0 {
                text.push_str(", ");
            }
            write(o, &mut text);
        }
        text.push_str(" FROM m WHERE ");
        write(&mut filter, &mut text);
        let want = reference(&rows, &filter, &outputs);
        let got = layer(&mut tx, &text);
        assert_eq!(got, want, "{text}");
        match got {
            Ok(rows) => kept += rows.len(),
            Err(_) => failed += 1,
        }
    }
    // Both outcomes are reached often.
    eprintln!("reference: {failed} of 600 failed, {kept} rows kept");
    assert!(failed > 30 && kept > 300, "failed {failed}, kept {kept}");
}

#[test]
fn where_e_and_not_e_and_e_is_null_partition_the_rows() {
    let (_c, _magoi, db) = setup_tables("sql_model_partition");
    let mut rng = Rng::new(102);
    let mut tx = db.begin().unwrap();
    let rows = rows(&mut rng, 14);
    setup(&mut tx, &rows);
    let (mut failed, mut split) = (0, 0);
    for _ in 0..300 {
        let mut g = Gen { rng: &mut rng };
        let mut filter = g.of(Type::Boolean, 4);
        let mut text = String::new();
        write(&mut filter, &mut text);
        let queries = [
            format!("SELECT id FROM m WHERE {text}"),
            format!("SELECT id FROM m WHERE NOT {text}"),
            format!("SELECT id FROM m WHERE {text} IS NULL"),
        ];
        let results: Vec<_> = queries.iter().map(|q| layer(&mut tx, q)).collect();
        if results.iter().all(Result::is_err) {
            failed += 1;
            continue;
        }
        let mut ids: Vec<Value> = Vec::new();
        for (q, result) in queries.iter().zip(&results) {
            let rows = result.as_ref().unwrap_or_else(|err| panic!("{q}: {err:?}"));
            ids.extend(rows.iter().map(|r| r[0].clone()));
        }
        ids.sort_by_key(|v| match v {
            Value::Integer(i) => *i,
            _ => unreachable!(),
        });
        let all: Vec<Value> = (0..rows.len() as i64).map(Value::Integer).collect();
        assert_eq!(ids, all, "{text}");
        if results
            .iter()
            .filter(|r| !r.as_ref().unwrap().is_empty())
            .count()
            > 1
        {
            split += 1;
        }
    }
    eprintln!("partition: {failed} of 300 failed, {split} split the rows");
    assert!(failed > 5 && split > 50, "failed {failed}, split {split}");
}
