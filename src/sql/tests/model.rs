//! Random expressions (`docs/sql-expressions-plan.md`, section 15, `model`): typed
//! expressions over a small table of every type, with NULLs, the REAL edge values and
//! both collations, checked two ways.
//!
//! - **A reference evaluator, written apart** from the layer's, from the plan's
//!   sections 5 to 9: the same rows, or the same error at the same span. It compares
//!   an INTEGER with a REAL by the REAL's exact binary value in `i128`, does INTEGER
//!   arithmetic in `i128`, and reads text by its characters. It runs the functions of
//!   `docs/sql-functions-plan.md` on `Vec<char>`, and `LIKE` by a matcher that recurses
//!   and tries every split for a `%`, slow and plainly right. A pattern is a constant
//!   of a small alphabet, or a column's value, which holds patterns too, so that a
//!   pattern read once and one read for each row are held to the same answer and the
//!   same error.
//! - **The partition check**: for a random BOOLEAN `e`, the rows of `WHERE e`, of
//!   `WHERE NOT e` and of `WHERE e IS NULL` are each row of the table exactly once, or
//!   all three queries fail.
//!
//! The reference takes a filter's conjuncts in the order written, so the layer is held to
//! it exactly with `FilterOrder::Written`; with the default, those that cannot fail first
//! (`docs/sql-filter-order-plan.md`), it is held to that plan's section 3 ([`fits`]).
//!
//! One statement in two is run with every `IN`'s list of constants searched, whatever its
//! length (`docs/sql-in-list-plan.md`, section 4), and now and then a list is long.
//!
//! The expressions are well typed and their collations agree, so the errors are those
//! of evaluation. Every compound form is written in parentheses, which widen its span:
//! the spans the reference reports are those. The generator and the reference are
//! `oracle`'s too, which runs them on a table with indexes.

use std::cmp::Ordering;

use super::support::{Sim, setup_tables};
use crate::model::tables::{Tx, Type, Value};
use crate::sql::exec;
use crate::sql::expr::list::{SEARCHED_FROM_AT, VALUES_SEARCHED};
use crate::sql::plan::{Choices, FilterOrder};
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
    /// A call of a function by its name, and its arguments.
    Call(&'static str, Vec<E>),
    /// `value [NOT] LIKE pattern [ESCAPE escape]`, and whether `NOT` is written.
    Like(Box<E>, Box<E>, Option<Box<E>>, bool),
    /// A column of one of a join's sources (`join_oracle`): the text written for it,
    /// its position in the joined row, and its column of [`COLUMNS`], whose type and
    /// collation it has.
    Field(String, usize, usize),
    /// Two rows of one length compared (`docs/sql-row-values-plan.md`, section 4), each
    /// pair of elements comparable.
    RowCmp(&'static str, Vec<E>, Vec<E>),
    /// `x [NOT] BETWEEN low AND high` of rows, and whether `NOT` is written.
    RowBetween(Vec<E>, Vec<E>, Vec<E>, bool),
    /// `x [NOT] IN ((...), ...)` of rows, and whether `NOT` is written.
    RowIn(Vec<E>, Vec<Vec<E>>, bool),
}

pub(super) fn e(kind: K) -> E {
    E { kind, span: (0, 0) }
}

impl E {
    /// Its form.
    pub(super) fn kind(&self) -> &K {
        &self.kind
    }

    /// Whether it is an INTEGER literal, which `ORDER BY` takes for a column's position.
    pub(super) fn is_integer_literal(&self) -> bool {
        matches!(self.kind, K::Lit(Value::Integer(_)))
    }

    /// Each of its nodes given to `f`, this one first, then its operands in order.
    pub(super) fn visit(&mut self, f: &mut dyn FnMut(&mut K)) {
        f(&mut self.kind);
        match &mut self.kind {
            K::Lit(_) | K::Col(_) | K::Field(..) => {}
            K::Not(a)
            | K::Neg(a)
            | K::IsNull(a, _)
            | K::IsBool(a, ..)
            | K::Cast(a, _)
            | K::Collate(a, _) => a.visit(f),
            K::Logic(_, list) | K::Call(_, list) => list.iter_mut().for_each(|a| a.visit(f)),
            K::Cmp(_, a, b) | K::Arith(_, a, b) => {
                a.visit(f);
                b.visit(f);
            }
            K::Between(a, b, c, _) => {
                a.visit(f);
                b.visit(f);
                c.visit(f);
            }
            K::In(a, list, _) => {
                a.visit(f);
                list.iter_mut().for_each(|x| x.visit(f));
            }
            K::Like(a, b, c, _) => {
                a.visit(f);
                b.visit(f);
                if let Some(c) = c {
                    c.visit(f);
                }
            }
            K::RowCmp(_, l, r) => {
                l.iter_mut().for_each(|a| a.visit(f));
                r.iter_mut().for_each(|a| a.visit(f));
            }
            K::RowBetween(x, low, high, _) => {
                for a in x.iter_mut().chain(low).chain(high) {
                    a.visit(f);
                }
            }
            K::RowIn(x, list, _) => {
                x.iter_mut().for_each(|a| a.visit(f));
                list.iter_mut().flatten().for_each(|a| a.visit(f));
            }
        }
    }

    /// Each column `K::Col(c)` made the field `f(c)` gives: its text and its position.
    pub(super) fn qualify(&mut self, f: &mut dyn FnMut(usize) -> (String, usize)) {
        self.visit(&mut |k| {
            if let K::Col(c) = k {
                let (text, at) = f(*c);
                *k = K::Field(text, at, *c);
            }
        });
    }

    /// Each field's text made what `f` makes of it.
    pub(super) fn rename(&mut self, f: &dyn Fn(&str) -> String) {
        self.visit(&mut |k| {
            if let K::Field(text, ..) = k {
                *text = f(text);
            }
        });
    }

    /// The operands of its top `AND`, nested ones too, as the parser merges them; or
    /// itself.
    pub(super) fn conjuncts(self) -> Vec<E> {
        match self.kind {
            K::Logic(true, list) => list.into_iter().flat_map(E::conjuncts).collect(),
            _ => vec![self],
        }
    }

    /// The conjuncts the layer binds it to (`docs/sql-row-values-plan.md`, section 5): a
    /// row `=` its pairs, in the order written; else itself (a row `BETWEEN` is one form).
    /// A join places each where its own tables are read.
    pub(super) fn bound_conjuncts(&self) -> Vec<E> {
        match &self.kind {
            K::RowCmp("=", l, r) => (l.iter().zip(r))
                .map(|(a, b)| e(K::Cmp("=", Box::new(a.clone()), Box::new(b.clone()))))
                .collect(),
            _ => vec![self.clone()],
        }
    }

    /// The column of [`COLUMNS`] it is, if it is a field.
    pub(super) fn field_column(&self) -> Option<usize> {
        match self.kind {
            K::Field(_, _, c) => Some(c),
            _ => None,
        }
    }

    /// The positions in the joined row of the fields it reads.
    pub(super) fn fields(&self) -> Vec<usize> {
        let mut found = Vec::new();
        self.clone().visit(&mut |k| {
            if let K::Field(_, at, _) = k
                && !found.contains(at)
            {
                found.push(*at);
            }
        });
        found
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
        K::Col(c) | K::Field(_, _, c) => match COLUMNS[*c].2 {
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

thread_local! {
    /// Whether a [`Gen`] of this thread writes long lists of constants now and then: only in
    /// the tests that search them ([`SearchHalf`]), so that what the other oracles draw is
    /// as it was.
    static LONG_LISTS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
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
                "x'y", "é", "a%", "_b", "%", "!", "a!%",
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
            Type::Boolean => match self.rng.below(13) {
                10 | 11 => self.like_form(d),
                12 => self.call(Type::Boolean, d),
                0 => e(K::Not(Box::new(self.of(Type::Boolean, d)))),
                1 => {
                    let n = 2 + self.rng.below(3);
                    let list = (0..n).map(|_| self.of(Type::Boolean, d)).collect();
                    e(K::Logic(self.rng.one_in(2), list))
                }
                2 | 3 if self.rng.one_in(5) => self.row_cmp(d),
                6 if self.rng.one_in(4) => self.row_between(d),
                7 if self.rng.one_in(4) => self.row_in(d),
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
                    if LONG_LISTS.get() && self.rng.one_in(4) {
                        list = self.long_list(&x, d);
                    }
                    e(K::In(Box::new(x), list, self.rng.one_in(2)))
                }
                _ => {
                    let from = self.pick(&[Type::Integer, Type::Real, Type::Text, Type::Boolean]);
                    e(K::Cast(Box::new(self.of(from, d)), Type::Boolean))
                }
            },
            Type::Integer => match self.rng.below(5) {
                4 => self.call(Type::Integer, d),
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
            Type::Real => match self.rng.below(5) {
                4 => self.call(Type::Real, d),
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
            Type::Text => match self.rng.below(5) {
                3 | 4 => self.call(Type::Text, d),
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
                if self.rng.one_in(3) {
                    return self.call(Type::Blob, d);
                }
                let from = self.pick(&[Type::Text, Type::Blob]);
                e(K::Cast(Box::new(self.of(from, d)), Type::Blob))
            }
        }
    }

    /// A call of a function that gives `ty`, its arguments of the types it takes
    /// exactly, or untyped NULLs (`docs/sql-functions-plan.md`, section 4).
    fn call(&mut self, ty: Type, d: u32) -> E {
        let (name, args): (&'static str, Vec<E>) = match (ty, self.rng.below(7)) {
            (Type::Integer, 0) => {
                let of = self.pick(&[Type::Text, Type::Blob]);
                ("length", vec![self.stored(of, d)])
            }
            (Type::Integer, 1) => ("instr", self.args(&[Type::Text, Type::Text], d)),
            (Type::Integer, 2) => ("mod", self.args(&[Type::Integer, Type::Integer], d)),
            (Type::Integer, 3) => ("abs", self.args(&[Type::Integer], d)),
            (Type::Real, 0 | 1) => ("abs", self.args(&[Type::Real], d)),
            (Type::Real, 2 | 3) => {
                let name = self.pick(&["round", "floor", "ceil"]);
                (name, self.args(&[Type::Real], d))
            }
            (Type::Text, 0) => {
                let name = self.pick(&["lower", "upper"]);
                (name, self.args(&[Type::Text], d))
            }
            (Type::Text | Type::Blob, 1 | 2) => {
                let mut args = self.args(&[ty, Type::Integer], d);
                if self.rng.one_in(2) {
                    args.push(self.stored(Type::Integer, d));
                }
                ("substr", args)
            }
            (Type::Text, 3) => {
                let name = self.pick(&["trim", "ltrim", "rtrim"]);
                let n = 1 + self.rng.below(2) as usize;
                (name, self.args(&[Type::Text, Type::Text][..n], d))
            }
            (Type::Text, 4) => {
                if self.rng.one_in(2) {
                    let args = self.args(&[Type::Text; 3], d);
                    ("replace", args)
                } else {
                    let n = 2 + self.rng.below(3) as usize;
                    ("concat", self.args(&[Type::Text; 4][..n], d))
                }
            }
            (_, k) if k % 2 == 0 => {
                let n = 2 + self.rng.below(2) as usize;
                let args = (0..n).map(|_| self.stored(ty, d)).collect();
                ("coalesce", args)
            }
            _ => {
                // `nullif`: the second compared with the first as `=` compares.
                let a = self.stored(ty, d);
                let other = match ty {
                    Type::Integer | Type::Real => self.pick(&[Type::Integer, Type::Real]),
                    ty => ty,
                };
                let b = self.stored(other, d);
                let b = agree(&a, b);
                ("nullif", vec![a, b])
            }
        };
        e(K::Call(name, args))
    }

    /// Arguments of these types exactly, or untyped NULLs.
    fn args(&mut self, types: &[Type], d: u32) -> Vec<E> {
        types.iter().map(|ty| self.stored(*ty, d)).collect()
    }

    /// A `LIKE`: a TEXT value, a pattern that is a constant of a small alphabet or any
    /// TEXT (a column's value among them), their collations made to agree, and now and
    /// then an escape, one character or not.
    fn like_form(&mut self, d: u32) -> E {
        let value = self.stored(Type::Text, d);
        let pattern = if self.rng.one_in(2) {
            let p = self.pick(&[
                "a%", "%", "_", "A_", "%b", "a", "ab%", "a!%", "%a%", "", "é_", "_%_", "%!%",
                "!_%", "A%B", "a!",
            ]);
            e(K::Lit(Value::text(p)))
        } else {
            self.stored(Type::Text, d)
        };
        let pattern = agree(&value, pattern);
        let escape = if self.rng.one_in(3) {
            let escape = if self.rng.one_in(2) {
                e(K::Lit(Value::text(
                    self.pick(&["!", "!", "a", "%", "", "!!"]),
                )))
            } else {
                self.stored(Type::Text, d)
            };
            Some(Box::new(escape))
        } else {
            None
        };
        e(K::Like(
            Box::new(value),
            Box::new(pattern),
            escape,
            self.rng.one_in(3),
        ))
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

    /// Two rows of two or three elements compared by one of the six operators
    /// (`docs/sql-row-values-plan.md`, section 4), each pair comparable.
    fn row_cmp(&mut self, d: u32) -> E {
        let n = 2 + self.rng.below(2);
        let (l, r) = (0..n).map(|_| self.comparable(d)).unzip();
        let op = self.pick(&["=", "<>", "<", "<=", ">", ">="]);
        e(K::RowCmp(op, l, r))
    }

    /// `x [NOT] BETWEEN low AND high` of rows of two or three elements.
    fn row_between(&mut self, d: u32) -> E {
        let n = 2 + self.rng.below(2);
        let (x, low): (Vec<E>, Vec<E>) = (0..n).map(|_| self.comparable(d)).unzip();
        let high = x.iter().map(|x| self.like(x, d)).collect();
        e(K::RowBetween(x, low, high, self.rng.one_in(2)))
    }

    /// `x [NOT] IN (...)` of rows of two or three elements: one row to three, or none.
    fn row_in(&mut self, d: u32) -> E {
        let n = 2 + self.rng.below(2);
        let (x, first): (Vec<E>, Vec<E>) = (0..n).map(|_| self.comparable(d)).unzip();
        let mut list = vec![first];
        for _ in 0..self.rng.below(3) {
            let row = x.iter().map(|x| self.like(x, d)).collect();
            list.push(row);
        }
        if self.rng.one_in(8) {
            list.clear();
        }
        e(K::RowIn(x, list, self.rng.one_in(2)))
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

    /// An `IN`'s list of 4 to 12 constants that compare with `x`, NULLs among them and a
    /// TEXT now and then of a collation of its own; in one list of four, one element is any
    /// expression (`docs/sql-in-list-plan.md`, section 4).
    fn long_list(&mut self, x: &E, d: u32) -> Vec<E> {
        let n = 4 + self.rng.below(9) as usize;
        let mut list: Vec<E> = (0..n).map(|_| self.constant_like(x)).collect();
        if self.rng.one_in(4) {
            let at = self.rng.below(n as u64) as usize;
            list[at] = self.like(x, d);
        }
        list
    }

    /// A constant that compares with `x`.
    fn constant_like(&mut self, x: &E) -> E {
        if self.rng.one_in(12) {
            return e(K::Lit(Value::Null));
        }
        let ty = match type_of(x) {
            Some(Type::Integer | Type::Real) => self.pick(&[Type::Integer, Type::Real]),
            Some(ty) => ty,
            None => self.any_type(),
        };
        let mut y = e(K::Lit(self.literal(ty)));
        if ty == Type::Text && self.rng.one_in(4) {
            y = e(K::Collate(Box::new(y), self.pick(&["binary", "nocase"])));
        }
        agree(x, y)
    }
}

/// The type the test gave `x`, `None` for an untyped NULL, by the plan's table.
pub(super) fn type_of(x: &E) -> Option<Type> {
    match &x.kind {
        K::Lit(v) => v.type_of(),
        K::Col(c) | K::Field(_, _, c) => Some(COLUMNS[*c].1),
        K::Neg(a) => type_of(a),
        K::Arith(_, a, b) => match (type_of(a), type_of(b)) {
            (Some(Type::Real), _) | (_, Some(Type::Real)) => Some(Type::Real),
            (Some(t), _) | (_, Some(t)) => Some(t),
            _ => None,
        },
        K::Cast(_, to) => Some(*to),
        K::Collate(..) => Some(Type::Text),
        K::Call(name, args) => match *name {
            "length" | "instr" | "mod" => Some(Type::Integer),
            "round" | "floor" | "ceil" => Some(Type::Real),
            "substr" | "abs" | "nullif" => type_of(&args[0]),
            "coalesce" => args.iter().find_map(type_of),
            _ => Some(Type::Text),
        },
        K::Not(_)
        | K::Logic(..)
        | K::Cmp(..)
        | K::IsNull(..)
        | K::IsBool(..)
        | K::Between(..)
        | K::In(..)
        | K::Like(..)
        | K::RowCmp(..)
        | K::RowBetween(..)
        | K::RowIn(..) => Some(Type::Boolean),
    }
}

/// `(e1, e2, ...)`, written.
fn write_row(row: &mut [E], out: &mut String) {
    out.push('(');
    for (k, a) in row.iter_mut().enumerate() {
        if k > 0 {
            out.push_str(", ");
        }
        write(a, out);
    }
    out.push(')');
}

// Writing.

pub(super) fn write(x: &mut E, out: &mut String) {
    let start = out.len();
    match &mut x.kind {
        K::Lit(v) => out.push_str(&literal_text(v)),
        K::Col(c) => out.push_str(COLUMNS[*c].0),
        K::Field(text, ..) => out.push_str(text),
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
        K::Call(name, args) => {
            out.push_str(name);
            out.push('(');
            for (k, a) in args.iter_mut().enumerate() {
                if k > 0 {
                    out.push_str(", ");
                }
                write(a, out);
            }
            out.push(')');
        }
        K::RowCmp(op, l, r) => {
            out.push('(');
            write_row(l, out);
            out.push_str(&format!(" {op} "));
            write_row(r, out);
            out.push(')');
        }
        K::RowBetween(x, low, high, negated) => {
            out.push('(');
            write_row(x, out);
            out.push_str(if *negated {
                " NOT BETWEEN "
            } else {
                " BETWEEN "
            });
            write_row(low, out);
            out.push_str(" AND ");
            write_row(high, out);
            out.push(')');
        }
        K::RowIn(x, list, negated) => {
            out.push('(');
            write_row(x, out);
            out.push_str(if *negated { " NOT IN (" } else { " IN (" });
            for (k, row) in list.iter_mut().enumerate() {
                if k > 0 {
                    out.push_str(", ");
                }
                write_row(row, out);
            }
            out.push_str("))");
        }
        K::Like(value, pattern, escape, negated) => {
            out.push('(');
            write(value, out);
            out.push_str(if *negated { " NOT LIKE " } else { " LIKE " });
            write(pattern, out);
            if let Some(escape) = escape {
                out.push_str(" ESCAPE ");
                write(escape, out);
            }
            out.push(')');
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
        Value::Stored(_) => unreachable!("no statement generated has an upload"),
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
        K::Col(c) | K::Field(_, c, _) => row[*c].clone(),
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
        K::Call(name, args) => {
            // Whatever the function, a result past the limit fails.
            let v = call(name, args, row, x.span)?;
            let len = match &v {
                Value::Text(s) => s.len(),
                Value::Blob(b) => b.len(),
                _ => 0,
            };
            if len > MAX_TEXT {
                return fail("a value too long");
            }
            v
        }
        K::RowCmp(op, l, r) => from_truth(row_cmp(op, l, r, row)?),
        K::RowBetween(x, low, high, negated) => {
            // `x >= low AND x <= high`. `x`'s elements are evaluated again for the second,
            // where the layer keeps them: the same values, and an element that fails fails
            // where the first comparison reached it, or the second first reaches it.
            let lower = row_cmp(">=", x, low, row)?;
            let within = if lower == Some(false) {
                Some(false)
            } else {
                match (lower, row_cmp("<=", x, high, row)?) {
                    (_, Some(false)) => Some(false),
                    (Some(true), Some(true)) => Some(true),
                    _ => None,
                }
            };
            from_truth(within.map(|w| w != *negated))
        }
        K::RowIn(x, list, negated) => {
            if list.is_empty() {
                return Ok(Value::Boolean(*negated));
            }
            let mut vx = Vec::with_capacity(x.len());
            for a in x {
                vx.push(eval(a, row)?);
            }
            let mut unknown = false;
            'rows: for y in list {
                let mut row_unknown = false;
                for ((a, va), b) in x.iter().zip(&vx).zip(y) {
                    let vb = eval(b, row)?;
                    match order(va, &vb, collation(a, b)) {
                        Some(Ordering::Equal) => {}
                        Some(_) => continue 'rows,
                        None => row_unknown = true,
                    }
                }
                if !row_unknown {
                    return Ok(Value::Boolean(!*negated));
                }
                unknown = true;
            }
            if unknown {
                Value::Null
            } else {
                Value::Boolean(*negated)
            }
        }
        K::Like(value, pattern, escape, negated) => {
            let v = eval(value, row)?;
            let p = eval(pattern, row)?;
            let esc = match escape {
                Some(escape) => Some(eval(escape, row)?),
                None => None,
            };
            let (Value::Text(v), Value::Text(p)) = (v, p) else {
                return Ok(Value::Null);
            };
            let esc = match esc {
                None => None,
                Some(Value::Text(e)) => {
                    let chars: Vec<char> = e.chars().collect();
                    if chars.len() != 1 {
                        return fail("a LIKE escape that is not one character");
                    }
                    Some(chars[0])
                }
                Some(_) => return Ok(Value::Null),
            };
            let mut tokens = Vec::new();
            let mut chars = p.chars();
            while let Some(c) = chars.next() {
                tokens.push(if Some(c) == esc {
                    match chars.next() {
                        Some(next) => Token::Literal(next),
                        None => return fail("a LIKE pattern that ends in its escape"),
                    }
                } else if c == '%' {
                    Token::Any
                } else if c == '_' {
                    Token::One
                } else {
                    Token::Literal(c)
                });
            }
            let nocase = collation(value, pattern) == "nocase";
            let v: Vec<char> = v.chars().collect();
            Value::Boolean(like_matches(&v, &tokens, nocase) != *negated)
        }
    })
}

/// Two rows compared by `op`, by section 4's tables: `=` the `AND` of the pairs and `<>`
/// their `OR`, each stopping where it is decided; the other four stopping at the first
/// pair that is not equal, NULL if it holds a NULL. Each pair's left element, then its
/// right, evaluated as it is reached.
fn row_cmp(op: &str, l: &[E], r: &[E], row: &[Value]) -> Result<Option<bool>, Failure> {
    let mut unknown = false;
    for (a, b) in l.iter().zip(r) {
        let (va, vb) = (eval(a, row)?, eval(b, row)?);
        let o = order(&va, &vb, collation(a, b));
        match op {
            "=" | "<>" => match o.map(|o| holds(op, o)) {
                Some(decides) if decides == (op == "<>") => return Ok(Some(decides)),
                Some(_) => {}
                None => unknown = true,
            },
            _ => match o {
                None => return Ok(None),
                Some(Ordering::Equal) => {}
                Some(o) => return Ok(Some(holds(op, o))),
            },
        }
    }
    Ok(match op {
        "=" | "<>" if unknown => None,
        "=" => Some(true),
        "<>" => Some(false),
        _ => Some(holds(op, Ordering::Equal)),
    })
}

/// A part of a `LIKE` pattern, as the reference reads it.
#[derive(Debug, Clone, Copy)]
enum Token {
    Literal(char),
    One,
    Any,
}

/// Whether `value` matches `pattern`, by trying every split for each `%`: slow, and
/// plainly right. A literal matches a character equal to it, under `nocase` with ASCII
/// letters in either case.
fn like_matches(value: &[char], pattern: &[Token], nocase: bool) -> bool {
    match pattern.split_first() {
        None => value.is_empty(),
        Some((Token::Any, rest)) => {
            (0..=value.len()).any(|k| like_matches(&value[k..], rest, nocase))
        }
        Some((Token::One, rest)) => !value.is_empty() && like_matches(&value[1..], rest, nocase),
        Some((Token::Literal(c), rest)) => {
            let equal = |a: char, b: char| {
                a == b || nocase && a.is_ascii() && b.is_ascii() && a.eq_ignore_ascii_case(&b)
            };
            !value.is_empty() && equal(*c, value[0]) && like_matches(&value[1..], rest, nocase)
        }
    }
}

/// The longest value a function makes, in bytes.
const MAX_TEXT: usize = 16 * 1024 * 1024;

/// A call, by the plan's sections 4 to 6: every argument evaluated from left to right,
/// then NULL if one is NULL, but `coalesce`, which stops at its first that is not NULL,
/// and `nullif`, which runs with a NULL second argument.
fn call(name: &str, args: &[E], row: &[Value], span: (usize, usize)) -> R {
    let fail = |what| Err((what, span));
    if name == "coalesce" {
        for a in args {
            let v = eval(a, row)?;
            if !v.is_null() {
                return Ok(v);
            }
        }
        return Ok(Value::Null);
    }
    let mut values = Vec::new();
    for a in args {
        values.push(eval(a, row)?);
    }
    if name == "nullif" {
        let equal = order(&values[0], &values[1], collation(&args[0], &args[1]));
        return Ok(if equal == Some(Ordering::Equal) {
            Value::Null
        } else {
            values[0].clone()
        });
    }
    if values.iter().any(Value::is_null) {
        return Ok(Value::Null);
    }
    let chars = |v: &Value| -> Vec<char> {
        match v {
            Value::Text(s) => s.chars().collect(),
            other => panic!("not TEXT: {other:?}"),
        }
    };
    let int = |v: &Value| match v {
        Value::Integer(i) => *i,
        other => panic!("not an INTEGER: {other:?}"),
    };
    let real = |v: &Value| match v {
        Value::Real(r) => *r,
        other => panic!("not a REAL: {other:?}"),
    };
    let text = |c: Vec<char>| Value::Text(c.into_iter().collect());
    let long = |c: &[char]| c.iter().map(|c| c.len_utf8()).sum::<usize>() > MAX_TEXT;
    Ok(match name {
        "length" => match &values[0] {
            Value::Blob(b) => Value::Integer(b.len() as i64),
            v => Value::Integer(chars(v).len() as i64),
        },
        "lower" => text(
            chars(&values[0])
                .iter()
                .map(char::to_ascii_lowercase)
                .collect(),
        ),
        "upper" => text(
            chars(&values[0])
                .iter()
                .map(char::to_ascii_uppercase)
                .collect(),
        ),
        "substr" => {
            let start = i128::from(int(&values[1]));
            let count = values.get(2).map(int);
            if count.is_some_and(|n| n < 0) {
                return fail("a negative length");
            }
            let keep = |p: usize| {
                let p = p as i128;
                start <= p && count.is_none_or(|n| p < start + i128::from(n))
            };
            match &values[0] {
                Value::Blob(b) => Value::Blob(
                    (1..=b.len())
                        .filter(|p| keep(*p))
                        .map(|p| b[p - 1])
                        .collect(),
                ),
                v => {
                    let c = chars(v);
                    text(
                        (1..=c.len())
                            .filter(|p| keep(*p))
                            .map(|p| c[p - 1])
                            .collect(),
                    )
                }
            }
        }
        "trim" | "ltrim" | "rtrim" => {
            let mut c = chars(&values[0]);
            let set = values.get(1).map_or(vec![' '], chars);
            if name != "rtrim" {
                while c.first().is_some_and(|x| set.contains(x)) {
                    c.remove(0);
                }
            }
            if name != "ltrim" {
                while c.last().is_some_and(|x| set.contains(x)) {
                    c.pop();
                }
            }
            text(c)
        }
        "replace" => {
            let (s, from, to) = (chars(&values[0]), chars(&values[1]), chars(&values[2]));
            if from.is_empty() {
                return Ok(values[0].clone());
            }
            let mut out = Vec::new();
            let mut i = 0;
            while i < s.len() {
                if s[i..].starts_with(&from) {
                    out.extend(&to);
                    i += from.len();
                } else {
                    out.push(s[i]);
                    i += 1;
                }
            }
            if long(&out) {
                return fail("a value too long");
            }
            text(out)
        }
        "instr" => {
            let (s, part) = (chars(&values[0]), chars(&values[1]));
            let at = (0..=s.len()).find(|&i| s[i..].starts_with(&part));
            Value::Integer(at.map_or(0, |i| i as i64 + 1))
        }
        "concat" => {
            let out: Vec<char> = values.iter().flat_map(chars).collect();
            if long(&out) {
                return fail("a value too long");
            }
            text(out)
        }
        "abs" => match &values[0] {
            Value::Integer(i) if *i == i64::MIN => return fail("integer overflow"),
            Value::Integer(i) => Value::Integer(i.abs()),
            v => Value::Real(f64::from_bits(real(v).to_bits() & !(1 << 63))),
        },
        "round" => {
            let r = real(&values[0]);
            if !r.is_finite() {
                Value::Real(r)
            } else {
                let whole = r.trunc();
                let half = (r - whole).abs() >= 0.5;
                Value::Real(if half { whole + r.signum() } else { whole })
            }
        }
        "floor" => Value::Real(real(&values[0]).floor()),
        "ceil" => Value::Real(real(&values[0]).ceil()),
        "mod" => {
            let (a, b) = (i128::from(int(&values[0])), i128::from(int(&values[1])));
            if b == 0 {
                return fail("division by zero");
            }
            Value::Integer((a % b) as i64)
        }
        other => panic!("no function {other}"),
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

/// The names of the functions the generator calls.
const FUNCTION_NAMES: [&str; 17] = [
    "length", "lower", "upper", "substr", "trim", "ltrim", "rtrim", "replace", "instr", "concat",
    "abs", "round", "floor", "ceil", "mod", "coalesce", "nullif",
];

/// The seed of the filters of several conjuncts (`docs/sql-filter-order-plan.md`, section 9).
const FILTER_ORDER_SEED: u64 = 0x4f52_4445;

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

/// What the layer gives for `text`, its filters' conjuncts in the order written: its rows,
/// or an evaluation error's `what` and span. Any other error fails the test.
fn layer(tx: &mut Tx<Sim>, text: &str) -> Rows {
    layer_by(tx, text, FilterOrder::Written)
}

/// What the layer gives for `text`, its filters' conjuncts in the order `order`.
fn layer_by(tx: &mut Tx<Sim>, text: &str, order: FilterOrder) -> Rows {
    let prepared = sql::prepare(text).unwrap_or_else(|err| panic!("{text}: {err}"));
    let choices = Choices {
        filter_order: Some(order),
        ..Choices::default()
    };
    let run = sql::create_plan_with(tx, &prepared, &Params::new(), &choices)
        .and_then(|plan| exec::run(tx, plan));
    match run {
        Ok(result) => Ok(result.rows().to_vec()),
        Err(Error::Evaluation { what, span }) => Err((what, (span.start, span.end))),
        Err(err) => panic!("{text}: {err:?}"),
    }
}

/// Whether `got`, what `SELECT id, outputs ... WHERE filter` gave over `rows` with its
/// filters' conjuncts in an order other than written, fits the reference by
/// `docs/sql-filter-order-plan.md`, section 3: where the reference runs, its rows; where it
/// fails, an error the reference gives for some row (its filter's in the order written, or
/// its outputs'), or the reference's rows passing over the rows whose filter fails, where
/// no row its filter keeps has outputs that fail.
pub(super) fn fits(rows: &[Vec<Value>], filter: &E, outputs: &[E], got: &Rows) -> bool {
    let conjuncts = filter_conjuncts(filter);
    let mut kept = Vec::new();
    let mut failures = Vec::new();
    let mut outputs_fail = false;
    for row in rows {
        match keeps(&conjuncts, row) {
            Err(f) => failures.push(f),
            Ok(false) => {}
            Ok(true) => {
                let mut made = vec![row[0].clone()];
                for o in outputs {
                    match eval(o, row) {
                        Ok(v) => made.push(v),
                        Err(f) => {
                            failures.push(f);
                            outputs_fail = true;
                            break;
                        }
                    }
                }
                kept.push(made);
            }
        }
    }
    match got {
        Ok(got) if failures.is_empty() => *got == kept,
        Ok(got) => *got == kept && !outputs_fail,
        Err(f) => failures.contains(f),
    }
}

/// The conjuncts the layer takes a filter's rows through, in turn: the operands of its top
/// `AND`, nested ones merged as the parser merges them, a row `=` its pairs, as the binder
/// binds them ([`E::conjuncts`], [`E::bound_conjuncts`]).
pub(super) fn filter_conjuncts(filter: &E) -> Vec<E> {
    (filter.clone().conjuncts().iter())
        .flat_map(E::bound_conjuncts)
        .collect()
}

/// Whether a filter of `conjuncts` ([`filter_conjuncts`]) keeps `row`, as the layer
/// tests a filter (`exec::keeps`, `docs/sql-from-merge-plan.md`, "After the
/// measurement"): each in turn, the row stopping at the first that is not TRUE, NULL as
/// well as FALSE, so that nothing after it is evaluated.
pub(super) fn keeps(conjuncts: &[E], row: &[Value]) -> Result<bool, Failure> {
    for c in conjuncts {
        if truth(&eval(c, row)?) != Some(true) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// What the reference gives for `SELECT id, outputs FROM m WHERE filter`.
pub(super) fn reference(rows: &[Vec<Value>], filter: &E, outputs: &[E]) -> Rows {
    let conjuncts = filter_conjuncts(filter);
    let mut out = Vec::new();
    for row in rows {
        if !keeps(&conjuncts, row)? {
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

pub(super) fn setup(tx: &mut Tx<Sim>, rows: &[Vec<Value>]) {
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

/// While it lives, this thread's [`Gen`]s write long lists of constants now and then, and
/// [`statement`](Self::statement) says which lists are searched
/// (`docs/sql-in-list-plan.md`, section 4). Dropped, by a panic too, both are as built.
pub(super) struct SearchHalf(());

impl SearchHalf {
    pub(super) fn start() -> Self {
        LONG_LISTS.set(true);
        SearchHalf(())
    }

    /// Has every list of constants searched, whatever its length, where `statement` is even,
    /// and those of `SEARCHED_FROM` elements or more where it is odd.
    pub(super) fn statement(&self, statement: u64) {
        SEARCHED_FROM_AT.set(statement.is_multiple_of(2).then_some(1));
    }
}

impl Drop for SearchHalf {
    fn drop(&mut self) {
        LONG_LISTS.set(false);
        SEARCHED_FROM_AT.set(None);
    }
}

/// Whether `x` holds a form over rows.
pub(super) fn has_row(x: &mut E) -> bool {
    let mut found = false;
    x.visit(&mut |k| {
        found |= matches!(k, K::RowCmp(..) | K::RowBetween(..) | K::RowIn(..));
    });
    found
}

#[test]
fn the_layer_agrees_with_a_reference() {
    let (_c, _magoi, db) = setup_tables("sql_model_reference");
    let mut rng = Rng::new(101);
    let mut tx = db.begin().unwrap();
    let rows = rows(&mut rng, 14);
    setup(&mut tx, &rows);
    let (mut failed, mut kept) = (0, 0);
    let (mut calls, mut likes, mut rows_of) = (0, 0, 0);
    // Statements whose filter's order evaluated changed what they gave.
    let mut moved = 0;
    let mut errors: std::collections::BTreeMap<&str, usize> = Default::default();
    let half = SearchHalf::start();
    let searched = VALUES_SEARCHED.get();
    for statement in 0..800 {
        half.statement(statement);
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
        // Those that cannot fail first, by section 3 of the filter-order plan.
        let ordered = layer_by(&mut tx, &text, FilterOrder::CannotFailFirst);
        assert!(
            fits(&rows, &filter, &outputs, &ordered),
            "{text}: {ordered:?}"
        );
        if ordered != got {
            moved += 1;
        }
        match got {
            Ok(rows) => kept += rows.len(),
            Err((what, _)) => {
                failed += 1;
                *errors.entry(what).or_default() += 1;
            }
        }
        calls += usize::from(
            FUNCTION_NAMES
                .iter()
                .any(|f| text.contains(&format!("{f}("))),
        );
        likes += usize::from(text.contains(" LIKE "));
        rows_of += usize::from(
            std::iter::once(&mut filter)
                .chain(&mut outputs)
                .any(has_row),
        );
    }
    // Both outcomes are reached often, and the calls and `LIKE`s with them.
    eprintln!(
        "reference: {failed} of 800 failed, {kept} rows kept, {calls} with calls, {likes} with LIKE"
    );
    eprintln!("reference: {errors:?}");
    assert!(failed > 30 && kept > 300, "failed {failed}, kept {kept}");
    assert!(calls > 300 && likes > 100, "calls {calls}, likes {likes}");
    eprintln!("reference: {rows_of} with forms over rows");
    assert!(rows_of > 60, "rows {rows_of}");
    // Filters of several conjuncts, drawn by a generator of their own
    // (`docs/sql-filter-order-plan.md`, section 9), so that the statements above are drawn
    // as they were: as written, the reference's; the default by its section 3.
    let mut rng = Rng::new(FILTER_ORDER_SEED);
    for statement in 0..400 {
        half.statement(statement);
        let mut g = Gen { rng: &mut rng };
        let n = 2 + g.rng.below(3) as usize;
        let mut filter = e(K::Logic(
            true,
            (0..n).map(|_| g.of(Type::Boolean, 2)).collect(),
        ));
        let mut output = g.of(Type::Integer, 1);
        let mut text = String::from("SELECT id, ");
        write(&mut output, &mut text);
        text.push_str(" FROM m WHERE ");
        write(&mut filter, &mut text);
        let outputs = [output];
        let want = reference(&rows, &filter, &outputs);
        let got = layer(&mut tx, &text);
        assert_eq!(got, want, "{text}");
        let ordered = layer_by(&mut tx, &text, FilterOrder::CannotFailFirst);
        assert!(
            fits(&rows, &filter, &outputs, &ordered),
            "{text}: {ordered:?}"
        );
        if ordered != got {
            moved += 1;
        }
    }
    let searched = VALUES_SEARCHED.get() - searched;
    eprintln!("reference: {searched} values searched for in a sorted list");
    assert!(searched > 200, "searched {searched}");
    eprintln!("reference: {moved} gave otherwise with those that cannot fail first");
    assert!(moved > 20, "moved {moved}");
    for what in [
        "a LIKE escape that is not one character",
        "a LIKE pattern that ends in its escape",
        "a negative length",
        "division by zero",
    ] {
        assert!(errors.contains_key(what), "{what}: {errors:?}");
    }
}

#[test]
fn where_e_and_not_e_and_e_is_null_partition_the_rows() {
    let (_c, _magoi, db) = setup_tables("sql_model_partition");
    let mut rng = Rng::new(102);
    let mut tx = db.begin().unwrap();
    let rows = rows(&mut rng, 14);
    setup(&mut tx, &rows);
    let half = SearchHalf::start();
    let (mut failed, mut split) = (0, 0);
    for statement in 0..300 {
        half.statement(statement);
        let mut g = Gen { rng: &mut rng };
        let mut filter = g.of(Type::Boolean, 4);
        let mut text = String::new();
        write(&mut filter, &mut text);
        // `IS TRUE` makes the filter one conjunct, evaluated whole, as the two beside it
        // are: a filter of several stops at the first that is not TRUE.
        let queries = [
            format!("SELECT id FROM m WHERE ({text}) IS TRUE"),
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
