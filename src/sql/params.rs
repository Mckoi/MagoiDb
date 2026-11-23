//! The values a statement's parameters take (`docs/sql-expressions-plan.md`, section
//! 10): how a parameter is numbered, its value, and the values no parameter used.

use sqlparse::Span;
use sqlparse::ast::Parameter;

use super::{Error, ParameterError};
use crate::model::tables::Value;

/// The values of a statement's parameters: positional ones in order, for `?` and
/// `?N`, and named ones by their whole name, prefix included (`:a`, `@a` and `$a` are
/// three parameters).
///
/// `?N` is parameter N, and a bare `?` takes the number after the largest so far in the
/// statement's text, the first being 1: so `?, ?5, ?` are 1, 5 and 6. A parameter is a
/// constant of its value's type when the plan is made, and `Value::Null` an untyped
/// NULL. A parameter with no value is [`ParameterError::NoValue`], and a value no
/// parameter uses [`ParameterError::Unused`], a gap in the numbers included.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Params {
    positional: Vec<Value>,
    named: Vec<(String, Value)>,
}

impl Params {
    /// No values.
    pub fn new() -> Self {
        Self::default()
    }

    /// The values of `?1`, `?2` and on, in order.
    pub fn positional(values: impl IntoIterator<Item = Value>) -> Self {
        Self {
            positional: values.into_iter().collect(),
            named: Vec::new(),
        }
    }

    /// The same values, and `value` for the parameter `name`, written with its prefix
    /// (`":a"`), in place of any value it had.
    pub fn named(mut self, name: impl Into<String>, value: Value) -> Self {
        let name = name.into();
        self.named.retain(|(n, _)| *n != name);
        self.named.push((name, value));
        self
    }

    /// How many values there are, positional and named.
    pub fn len(&self) -> usize {
        self.positional.len() + self.named.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// What a statement's planning has used of the values, nothing yet.
    pub(super) fn uses(&self) -> Uses {
        Uses {
            largest: 0,
            positional: vec![false; self.positional.len()],
            named: vec![false; self.named.len()],
        }
    }

    /// The value of `parameter`, written at `span`: numbered by `uses`, and marked
    /// used there. Called for each parameter in the order of the statement's text.
    pub(super) fn value(
        &self,
        uses: &mut Uses,
        parameter: &Parameter,
        span: Span,
    ) -> Result<Value, Error> {
        let no_value = |name: String| Error::Parameter {
            kind: ParameterError::NoValue,
            name,
            span: Some(span),
        };
        match parameter {
            Parameter::Named { prefix, name } => {
                let name = format!("{prefix}{name}");
                match self.named.iter().position(|(n, _)| *n == name) {
                    Some(i) => {
                        uses.named[i] = true;
                        Ok(self.named[i].1.clone())
                    }
                    None => Err(no_value(name)),
                }
            }
            Parameter::Positional | Parameter::Numbered(_) => {
                let number = match parameter {
                    Parameter::Numbered(n) => *n,
                    _ => uses.largest.saturating_add(1),
                };
                uses.largest = uses.largest.max(number);
                let i = number as usize - 1;
                match self.positional.get(i) {
                    Some(value) => {
                        uses.positional[i] = true;
                        Ok(value.clone())
                    }
                    None => Err(no_value(format!("?{number}"))),
                }
            }
        }
    }

    /// Refuses the first value no parameter used: by number, then named ones in the
    /// order given. Run after everything else is checked.
    pub(super) fn check_used(&self, uses: &Uses) -> Result<(), Error> {
        let unused = |name: String| Error::Parameter {
            kind: ParameterError::Unused,
            name,
            span: None,
        };
        if let Some(i) = uses.positional.iter().position(|used| !used) {
            return Err(unused(format!("?{}", i + 1)));
        }
        if let Some(i) = uses.named.iter().position(|used| !used) {
            return Err(unused(self.named[i].0.clone()));
        }
        Ok(())
    }
}

/// The values a statement's planning used, and the largest number a positional
/// parameter has taken so far.
#[derive(Debug)]
pub(super) struct Uses {
    largest: u32,
    positional: Vec<bool>,
    named: Vec<bool>,
}
