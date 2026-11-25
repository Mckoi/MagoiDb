//! The table of functions (`docs/sql-functions-plan.md`, sections 3 to 7): each name
//! the layer knows, scalar or an aggregate; for a scalar function the numbers of
//! arguments it takes, the types of each, the type of its result, and the dispatch to
//! the code that runs it ([`super::text`]).
//!
//! - **The names are stored in lower case** and found by the rule of names
//!   (`names::function`): `LENGTH(x)` is `length`, `"LENGTH"(x)` is no function. No two
//!   differ only in case, and none is a reserved word.
//! - **The aggregates** (`docs/sql-aggregates-plan.md`, section 4): `count`, `sum`,
//!   `avg`, `min` and `max`, each with [`AggregateFn`]'s count of arguments, the types
//!   it takes and the type it gives. Where one may stand is the walk's
//!   (`bind::check_supported`); its state for a group is `aggregate.rs`'s.
//! - **Types are strict**: an argument is of a type the function names, or an untyped
//!   NULL; nothing converts to fit.
//! - **Every function gives the same result for the same arguments**, so a call whose
//!   arguments are constants is folded when the plan is made.
//!
//! **Adding a function**: a variant of [`Function`], its row in [`FUNCTIONS`], its arms
//! in [`Function::spec`], [`Function::takes`] and [`Function::result`], its code in
//! `text.rs` and its arm in [`run`]; its rows in the tests of `functions`, `types` and
//! `model`, script cases, and the client guide's section on functions.

use std::borrow::Cow;

use sqlparse::Span;

use super::{Fails, text};
use crate::model::tables::{Type, Value};

/// A scalar function of the table. `Copy`, with a derived `Debug` and `PartialEq`, so
/// that a plan prints and compares it by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::sql) enum Function {
    Length,
    Lower,
    Upper,
    Substr,
    Trim,
    Ltrim,
    Rtrim,
    Replace,
    Instr,
    Concat,
    Abs,
    Round,
    Floor,
    Ceil,
    Mod,
    Coalesce,
    Nullif,
}

/// An aggregate of the table (`docs/sql-aggregates-plan.md`, section 4). `Copy`, with
/// a derived `Debug` and `PartialEq`, as [`Function`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::sql) enum AggregateFn {
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

/// What a name of the table is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::sql) enum Named {
    Scalar(Function),
    Aggregate(AggregateFn),
}

/// The table of functions: each name, in lower case, and what it is.
pub(in crate::sql) const FUNCTIONS: [(&str, Named); 22] = [
    ("length", Named::Scalar(Function::Length)),
    ("lower", Named::Scalar(Function::Lower)),
    ("upper", Named::Scalar(Function::Upper)),
    ("substr", Named::Scalar(Function::Substr)),
    ("trim", Named::Scalar(Function::Trim)),
    ("ltrim", Named::Scalar(Function::Ltrim)),
    ("rtrim", Named::Scalar(Function::Rtrim)),
    ("replace", Named::Scalar(Function::Replace)),
    ("instr", Named::Scalar(Function::Instr)),
    ("concat", Named::Scalar(Function::Concat)),
    ("abs", Named::Scalar(Function::Abs)),
    ("round", Named::Scalar(Function::Round)),
    ("floor", Named::Scalar(Function::Floor)),
    ("ceil", Named::Scalar(Function::Ceil)),
    ("mod", Named::Scalar(Function::Mod)),
    ("coalesce", Named::Scalar(Function::Coalesce)),
    ("nullif", Named::Scalar(Function::Nullif)),
    ("count", Named::Aggregate(AggregateFn::Count)),
    ("sum", Named::Aggregate(AggregateFn::Sum)),
    ("avg", Named::Aggregate(AggregateFn::Avg)),
    ("min", Named::Aggregate(AggregateFn::Min)),
    ("max", Named::Aggregate(AggregateFn::Max)),
];

/// A function's numbers of arguments and the texts of its refusals.
pub(in crate::sql) struct Spec {
    /// The fewest arguments.
    pub(in crate::sql) min: usize,
    /// The most, `None` for no limit.
    pub(in crate::sql) max: Option<usize>,
    /// The refusal of another number of arguments, `Invalid` at the call.
    pub(in crate::sql) count: &'static str,
    /// The refusal of an argument's type, or of two that disagree, `Type`.
    pub(in crate::sql) types: &'static str,
}

/// What an argument of a function may be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::sql) enum Takes {
    /// TEXT.
    Text,
    /// TEXT or a BLOB.
    TextOrBlob,
    /// An INTEGER.
    Integer,
    /// A REAL.
    Real,
    /// An INTEGER or a REAL.
    Number,
    /// Any type the typed arguments before it have, refused at the call if it differs
    /// (`coalesce`).
    Agreeing,
    /// Anything, the second compared with the first as `=` compares (`nullif`).
    Comparable,
}

impl Takes {
    /// Whether an argument of type `ty` is taken. [`Takes::Agreeing`] and
    /// [`Takes::Comparable`] take any type here: the binder checks them against the
    /// other arguments.
    pub(in crate::sql) fn holds(self, ty: Type) -> bool {
        match self {
            Takes::Text => ty == Type::Text,
            Takes::TextOrBlob => matches!(ty, Type::Text | Type::Blob),
            Takes::Integer => ty == Type::Integer,
            Takes::Real => ty == Type::Real,
            Takes::Number => matches!(ty, Type::Integer | Type::Real),
            Takes::Agreeing | Takes::Comparable => true,
        }
    }
}

impl Function {
    /// The numbers of arguments the function takes, and the texts of its refusals.
    pub(in crate::sql) fn spec(self) -> Spec {
        let (min, max, count, types) = match self {
            Function::Length => (
                1,
                Some(1),
                "`length` takes one argument",
                "`length` takes TEXT or a BLOB",
            ),
            Function::Lower => (
                1,
                Some(1),
                "`lower` takes one argument",
                "`lower` takes TEXT",
            ),
            Function::Upper => (
                1,
                Some(1),
                "`upper` takes one argument",
                "`upper` takes TEXT",
            ),
            Function::Substr => (
                2,
                Some(3),
                "`substr` takes two or three arguments",
                "`substr` takes TEXT or a BLOB, then INTEGERs",
            ),
            Function::Trim => (
                1,
                Some(2),
                "`trim` takes one or two arguments",
                "`trim` takes TEXT",
            ),
            Function::Ltrim => (
                1,
                Some(2),
                "`ltrim` takes one or two arguments",
                "`ltrim` takes TEXT",
            ),
            Function::Rtrim => (
                1,
                Some(2),
                "`rtrim` takes one or two arguments",
                "`rtrim` takes TEXT",
            ),
            Function::Replace => (
                3,
                Some(3),
                "`replace` takes three arguments",
                "`replace` takes TEXT",
            ),
            Function::Instr => (
                2,
                Some(2),
                "`instr` takes two arguments",
                "`instr` takes TEXT",
            ),
            Function::Concat => (
                2,
                None,
                "`concat` takes two or more arguments",
                "`concat` takes TEXT",
            ),
            Function::Abs => (
                1,
                Some(1),
                "`abs` takes one argument",
                "`abs` takes a number",
            ),
            Function::Round => (
                1,
                Some(1),
                "`round` takes one argument",
                "`round` takes a REAL",
            ),
            Function::Floor => (
                1,
                Some(1),
                "`floor` takes one argument",
                "`floor` takes a REAL",
            ),
            Function::Ceil => (
                1,
                Some(1),
                "`ceil` takes one argument",
                "`ceil` takes a REAL",
            ),
            Function::Mod => (
                2,
                Some(2),
                "`mod` takes two arguments",
                "`mod` takes INTEGERs",
            ),
            Function::Coalesce => (
                2,
                None,
                "`coalesce` takes two or more arguments",
                "`coalesce` takes values of one type",
            ),
            Function::Nullif => (
                2,
                Some(2),
                "`nullif` takes two arguments",
                "`nullif` takes two values of one type",
            ),
        };
        Spec {
            min,
            max,
            count,
            types,
        }
    }

    /// What the argument at position `i` (from 0) may be, `i` within the count.
    pub(in crate::sql) fn takes(self, i: usize) -> Takes {
        match (self, i) {
            (Function::Length, _) | (Function::Substr, 0) => Takes::TextOrBlob,
            (Function::Substr, _) | (Function::Mod, _) => Takes::Integer,
            (
                Function::Lower
                | Function::Upper
                | Function::Trim
                | Function::Ltrim
                | Function::Rtrim
                | Function::Replace
                | Function::Instr
                | Function::Concat,
                _,
            ) => Takes::Text,
            (Function::Abs, _) => Takes::Number,
            (Function::Round | Function::Floor | Function::Ceil, _) => Takes::Real,
            (Function::Coalesce, _) => Takes::Agreeing,
            (Function::Nullif, _) => Takes::Comparable,
        }
    }

    /// The type of a call's result from its arguments' types, `None` for an untyped
    /// NULL: a result whose type follows an argument's has none when every such
    /// argument is an untyped NULL.
    pub(in crate::sql) fn result(self, args: &[Option<Type>]) -> Option<Type> {
        match self {
            Function::Length | Function::Instr | Function::Mod => Some(Type::Integer),
            Function::Lower
            | Function::Upper
            | Function::Trim
            | Function::Ltrim
            | Function::Rtrim
            | Function::Replace
            | Function::Concat => Some(Type::Text),
            Function::Round | Function::Floor | Function::Ceil => Some(Type::Real),
            Function::Substr | Function::Abs | Function::Nullif => args[0],
            Function::Coalesce => args.iter().find_map(|ty| *ty),
        }
    }
}

impl AggregateFn {
    /// The refusal of a call with another number of arguments, `Invalid` at the call:
    /// one argument each, or `*` for `count`.
    pub(in crate::sql) fn count_text(self) -> &'static str {
        match self {
            AggregateFn::Count => "`count` takes one argument or `*`",
            AggregateFn::Sum => "`sum` takes one argument",
            AggregateFn::Avg => "`avg` takes one argument",
            AggregateFn::Min => "`min` takes one argument",
            AggregateFn::Max => "`max` takes one argument",
        }
    }

    /// Whether an argument of type `ty` is taken, and the refusal of one that is not,
    /// `Type` at the argument: `sum` and `avg` take a number, the others any type.
    pub(in crate::sql) fn takes(self, ty: Type) -> Result<(), &'static str> {
        match self {
            AggregateFn::Sum if !matches!(ty, Type::Integer | Type::Real) => {
                Err("`sum` takes a number")
            }
            AggregateFn::Avg if !matches!(ty, Type::Integer | Type::Real) => {
                Err("`avg` takes a number")
            }
            _ => Ok(()),
        }
    }

    /// Whether the aggregate compares its values, as `min` and `max` do, so that a TEXT
    /// argument needs its collation.
    pub(in crate::sql) fn orders(self) -> bool {
        matches!(self, AggregateFn::Min | AggregateFn::Max)
    }

    /// The type of its result from its argument's (`None` for `count(*)` and for an
    /// untyped NULL): `count` an INTEGER, `avg` a REAL, the others the argument's.
    pub(in crate::sql) fn result(self, arg: Option<Type>) -> Option<Type> {
        match self {
            AggregateFn::Count => Some(Type::Integer),
            AggregateFn::Avg => Some(Type::Real),
            AggregateFn::Sum | AggregateFn::Min | AggregateFn::Max => arg,
        }
    }
}

/// The value of a call of `function` on `args`, none of them NULL, `nullif` and
/// `coalesce` aside, which the evaluator runs itself. Its errors are `Evaluation`, at
/// `span`, the call's.
pub(in crate::sql) fn run(function: Function, args: &[Cow<'_, Value>], span: Span) -> Fails<Value> {
    let arg = |i: usize| -> &Value { &args[i] };
    let opt = |i: usize| -> Option<&Value> { args.get(i).map(|v| &**v) };
    match function {
        Function::Length => text::length(arg(0), span),
        Function::Lower => text::lower(arg(0), span),
        Function::Upper => text::upper(arg(0), span),
        Function::Substr => text::substr(arg(0), arg(1), opt(2), span),
        Function::Trim => text::trim(arg(0), opt(1), true, true, span),
        Function::Ltrim => text::trim(arg(0), opt(1), true, false, span),
        Function::Rtrim => text::trim(arg(0), opt(1), false, true, span),
        Function::Replace => text::replace(arg(0), arg(1), arg(2), span),
        Function::Instr => text::instr(arg(0), arg(1), span),
        Function::Concat => text::concat(args, span),
        Function::Abs => text::abs(arg(0), span),
        Function::Round => text::round(arg(0), f64::round, span),
        Function::Floor => text::round(arg(0), f64::floor, span),
        Function::Ceil => text::round(arg(0), f64::ceil, span),
        Function::Mod => text::modulo(arg(0), arg(1), span),
        Function::Coalesce | Function::Nullif => {
            unreachable!("the evaluator runs `coalesce` and `nullif` itself")
        }
    }
}
