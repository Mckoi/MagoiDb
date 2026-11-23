//! The values a statement's parameters take.

use super::Error;
use crate::model::tables::Value;

/// The values of a statement's parameters: positional ones in order, for `?` and
/// `?N`, and named ones by their whole name, prefix included (`:a`, `@a` and `$a` are
/// three parameters).
///
/// No statement the layer runs yet can hold a parameter, so values given to one are
/// refused ([`Error::Parameters`]).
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

    /// Refuses values for a statement with no parameters.
    pub(super) fn check_none(&self) -> Result<(), Error> {
        if !self.is_empty() {
            return Err(Error::Parameters {
                expected: 0,
                given: self.len(),
            });
        }
        Ok(())
    }
}
