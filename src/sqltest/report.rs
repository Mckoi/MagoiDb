//! Failures, and the text of what a step gave (`docs/sql-test-suite-plan.md`,
//! sections 5 and 7): carets drawn from a span and read back to one, an outcome as the
//! expectation that would pass, and an expectation written as a script writes it.
//!
//! **Carets.** A span is drawn as a line of carets under each line of the statement it
//! covers, a caret under each character, so a span counts bytes and a caret marks a
//! character. An empty span at the end of the text is one caret under the script's
//! `;`. What carets cannot draw (another empty span, a span over a line of which it
//! holds no character) is written `@span <start>..<end>`.

use std::fmt;

use super::format::{
    Columns, Detail, ErrorExpect, Expect, ParamValues, Rejected, Rows, SpanExpect, TableRef,
    Variant,
};
use super::value::{self, Row};
use crate::engine;
use crate::model::tables::{self, Rejection, Type};
use crate::sql::{self, ResultSet, Span};

/// A step that failed.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Failure {
    /// The file, as `<folder>/<name>`.
    pub(super) file: String,
    pub(super) test: String,
    /// The step's line, from 1.
    pub(super) line: usize,
    /// The statement as the script writes it, or what the step is.
    pub(super) step: String,
    pub(super) problem: Problem,
}

/// Why a step failed. Rows and errors are held as a script writes them.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Problem {
    /// The statement failed, and no error was expected: the error, under the statement.
    Failed(Vec<String>),
    /// The statement succeeded, and an error was expected: what it gave.
    Succeeded(Vec<String>),
    /// A query whose result nothing checks: what it gave.
    Unchecked(Vec<String>),
    /// Rows expected of a statement that returned no columns.
    NoColumns,
    /// Rows in any order: the rows expected and not given, and those given and not
    /// expected.
    Rows {
        missing: Vec<String>,
        unexpected: Vec<String>,
    },
    /// Rows in order: all of each.
    Order {
        expected: Vec<String>,
        got: Vec<String>,
    },
    Count {
        expected: usize,
        got: usize,
    },
    /// `@changed`: another count of rows changed.
    Changed {
        expected: u64,
        got: u64,
    },
    Columns {
        expected: Vec<String>,
        got: Vec<String>,
    },
    /// Another error than the one expected: the part that differs, and each error in
    /// full under the statement.
    Error {
        part: ErrorPart,
        expected: Vec<String>,
        got: Vec<String>,
    },
    /// A `@bless` left in a run that does not bless.
    Bless,
    /// `@insert`: the table is not there, or `tables` refused a row.
    Insert(String),
    /// A transaction did not begin.
    Begin(String),
    /// A commit that must succeed failed: the rejection as `@commit` writes one, or
    /// what `@error Db` would say.
    Commit(String),
    /// A commit expected rejected went through: the rejection expected.
    NotRejected {
        expected: String,
    },
    /// A commit was rejected otherwise than expected, or failed: what was expected, and
    /// what came, as `Commit` holds it.
    Rejection {
        expected: String,
        got: String,
    },
    /// A step of a setup failed.
    Setup {
        setup: String,
        problem: Box<Problem>,
    },
}

/// The part of an error that is not the one expected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ErrorPart {
    Variant,
    Detail,
    Span,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "sqltests/{}.sqltest:{}: in test `{}`:",
            self.file, self.line, self.test
        )?;
        for line in self.step.split('\n') {
            writeln!(f, "    | {line}")?;
        }
        write_problem(f, &self.problem)
    }
}

fn write_lines(f: &mut fmt::Formatter<'_>, title: &str, lines: &[String]) -> fmt::Result {
    writeln!(f, "  {title}")?;
    if lines.is_empty() {
        writeln!(f, "    (none)")?;
    }
    for line in lines {
        for part in line.split('\n') {
            writeln!(f, "    | {part}")?;
        }
    }
    Ok(())
}

fn write_problem(f: &mut fmt::Formatter<'_>, problem: &Problem) -> fmt::Result {
    match problem {
        Problem::Failed(got) => write_lines(f, "failed, where it should succeed:", got),
        Problem::Succeeded(got) => {
            write_lines(f, "succeeded, where an error was expected, and gave:", got)
        }
        Problem::Unchecked(got) => write_lines(
            f,
            "returned columns, and nothing checks them (write `@rows` or `@count`):",
            got,
        ),
        Problem::NoColumns => writeln!(
            f,
            "  returned no columns, where rows were expected (a statement that is no query has no expectation)"
        ),
        Problem::Rows {
            missing,
            unexpected,
        } => {
            write_lines(f, "rows expected and not given:", missing)?;
            write_lines(f, "rows given and not expected:", unexpected)
        }
        Problem::Order { expected, got } => {
            write_lines(f, "rows expected, in order:", expected)?;
            write_lines(f, "rows given:", got)
        }
        Problem::Count { expected, got } => {
            writeln!(f, "  {got} rows, where {expected} were expected")
        }
        Problem::Changed { expected, got } => {
            writeln!(f, "  changed {got} rows, where {expected} were expected")
        }
        Problem::Columns { expected, got } => {
            writeln!(f, "  columns {got:?}, where {expected:?} were expected")
        }
        Problem::Error {
            part,
            expected,
            got,
        } => {
            let part = match part {
                ErrorPart::Variant => "variant",
                ErrorPart::Detail => "detail",
                ErrorPart::Span => "span",
            };
            write_lines(
                f,
                &format!("another error, by its {part}; expected:"),
                expected,
            )?;
            write_lines(f, "got:", got)
        }
        Problem::Bless => writeln!(
            f,
            "  `@bless` left in: run with SQLTEST_BLESS=1, and read the diff"
        ),
        Problem::Insert(why) => writeln!(f, "  the `@insert` failed: {why}"),
        Problem::Begin(why) => writeln!(f, "  the transaction did not begin: {why}"),
        Problem::Commit(why) => writeln!(f, "  the commit failed: {why}"),
        Problem::NotRejected { expected } => {
            writeln!(
                f,
                "  the commit went through, where it was to be {expected}"
            )
        }
        Problem::Rejection { expected, got } => {
            writeln!(f, "  the commit was {got}, where it was to be {expected}")
        }
        Problem::Setup { setup, problem } => {
            writeln!(f, "  in the setup `{setup}`:")?;
            write_problem(f, problem)
        }
    }
}

// Carets.

/// The lines of `text`, each with the byte it starts at.
fn text_lines(text: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut start = 0;
    for line in text.split('\n') {
        out.push((start, line));
        start += line.len() + 1;
    }
    out
}

/// The caret lines that draw `span` under the lines of `text`, each with the index of
/// the line it is under; `None` if carets cannot draw it.
pub(super) fn draw_carets(text: &str, span: Span) -> Option<Vec<(usize, String)>> {
    if span.start > span.end
        || span.end > text.len()
        || !text.is_char_boundary(span.start)
        || !text.is_char_boundary(span.end)
    {
        return None;
    }
    let lines = text_lines(text);
    let last = lines.len() - 1;
    if span.start == span.end {
        if span.start != text.len() {
            return None;
        }
        let col = lines[last].1.chars().count();
        return Some(vec![(last, format!("{}^", " ".repeat(col)))]);
    }
    let mut out = Vec::new();
    for (k, &(ls, line)) in lines.iter().enumerate() {
        let le = ls + line.len();
        // The line and the line feed after it.
        let region_end = if k == last { le } else { le + 1 };
        if span.start >= region_end || span.end <= ls {
            continue;
        }
        let (s, e) = (span.start.max(ls), span.end.min(le));
        if s >= e {
            return None;
        }
        let col = text[ls..s].chars().count();
        let n = text[s..e].chars().count();
        out.push((k, format!("{}{}", " ".repeat(col), "^".repeat(n))));
    }
    let marks: Vec<(usize, &str)> = out.iter().map(|(k, c)| (*k, c.as_str())).collect();
    (span_of_marks(text, &marks).ok() == Some(span)).then_some(out)
}

/// The span that caret lines draw on `text`, each with the index of the line it is
/// under, the lines in order. Refused unless the carets are exactly what
/// [`draw_carets`] draws for that span.
pub(super) fn read_carets(text: &str, marks: &[(usize, &str)]) -> Result<Span, String> {
    let span = span_of_marks(text, marks)?;
    let drawn = draw_carets(text, span);
    let same = drawn.is_some_and(|drawn| {
        drawn.len() == marks.len()
            && drawn
                .iter()
                .zip(marks)
                .all(|((k, c), (mk, mc))| k == mk && c.as_str() == mc.trim_end())
    });
    if !same {
        return Err(
            "carets that draw no span: a caret under each character of it, \
                    from its start to the end of its first line, under all of each line \
                    between, and from the start of its last line"
                .to_string(),
        );
    }
    Ok(span)
}

/// The span from the first caret of the first line to the last of the last line.
fn span_of_marks(text: &str, marks: &[(usize, &str)]) -> Result<Span, String> {
    let lines = text_lines(text);
    let run = |caret: &str| -> Result<(usize, usize), String> {
        let caret = caret.trim_end();
        let col = caret.len() - caret.trim_start_matches(' ').len();
        if !caret[col..].bytes().all(|b| b == b'^') {
            return Err("a caret line in two runs".to_string());
        }
        Ok((col, caret.len() - col))
    };
    let byte_at = |k: usize, col: usize| -> Result<usize, String> {
        let (ls, line) = lines[k];
        if col == line.chars().count() {
            return Ok(ls + line.len());
        }
        line.char_indices()
            .nth(col)
            .map(|(i, _)| ls + i)
            .ok_or_else(|| "carets past the end of the line".to_string())
    };
    let (Some(&(k0, first)), Some(&(k1, last))) = (marks.first(), marks.last()) else {
        return Err("no carets".to_string());
    };
    let (c0, _) = run(first)?;
    let (d0, dn) = run(last)?;
    let last_line = lines.len() - 1;
    if marks.len() == 1 && k0 == last_line && dn == 1 && c0 == lines[last_line].1.chars().count() {
        return Ok(Span::new(text.len(), text.len()));
    }
    let start = byte_at(k0, c0)?;
    let end = byte_at(k1, d0 + dn)?;
    if start >= end {
        return Err("carets past the end of the line".to_string());
    }
    Ok(Span::new(start, end))
}

// What a statement gave.

/// What a statement gave, as the expectation that would pass. `like` is the
/// expectation it is to replace: a `@count` stays a count, and `@rows ordered` keeps
/// the order given; other rows are sorted by their text.
pub(super) fn expect_of(outcome: &Result<ResultSet, sql::Error>, like: &Expect) -> Expect {
    let result = match outcome {
        Err(err) => return Expect::Error(error_expect(err)),
        // A write that changed a row is blessed with its count.
        Ok(result) if result.columns().is_empty() && result.rows_changed() > 0 => {
            return Expect::Changed(result.rows_changed());
        }
        Ok(result) if result.columns().is_empty() => return Expect::Nothing,
        Ok(result) => result,
    };
    let rows = match like {
        Expect::Result {
            rows: Rows::Count(_),
            ..
        } => Rows::Count(result.len()),
        Expect::Result {
            rows: Rows::Rows { ordered: true, .. },
            ..
        } => Rows::Rows {
            ordered: true,
            rows: result.rows().to_vec(),
        },
        _ => Rows::Rows {
            ordered: false,
            rows: value::sorted(result.rows()),
        },
    };
    Expect::Result {
        columns: Some(Columns {
            names: result.columns().to_vec(),
            types: Some(result.types().to_vec()),
        }),
        rows,
    }
}

/// An error, as the expectation that it passes in full.
pub(super) fn error_expect(err: &sql::Error) -> ErrorExpect {
    let span = match (span_of(err), err) {
        (Some(span), _) => SpanExpect::At(span),
        // The variants whose span is optional: written `@span none`.
        (None, sql::Error::Unsupported { .. } | sql::Error::Parameter { .. }) => SpanExpect::None,
        // The variants that never have one: nothing written.
        (None, _) => SpanExpect::Unchecked,
    };
    ErrorExpect {
        variant: variant_of(err),
        detail: Some(detail_of(err)),
        span,
    }
}

pub(super) fn variant_of(err: &sql::Error) -> Variant {
    match err {
        sql::Error::Parse(_) => Variant::Parse,
        sql::Error::Unsupported { .. } => Variant::Unsupported,
        sql::Error::Name { .. } => Variant::Name,
        sql::Error::Invalid { .. } => Variant::Invalid,
        sql::Error::Type { .. } => Variant::Type,
        sql::Error::Evaluation { .. } => Variant::Evaluation,
        sql::Error::Parameter { .. } => Variant::Parameter,
        sql::Error::Db(_) => Variant::Db,
        sql::Error::Stopped(_) => unreachable!("no script gives a flag"),
    }
}

/// An error's detail in full.
pub(super) fn detail_of(err: &sql::Error) -> Detail {
    match err {
        sql::Error::Parse(err) => Detail::Message(err.message.clone()),
        sql::Error::Unsupported { what, .. }
        | sql::Error::Invalid { what, .. }
        | sql::Error::Evaluation { what, .. } => Detail::Message(what.to_string()),
        sql::Error::Name { kind, name, .. } => Detail::Name(*kind, Some(name.clone())),
        sql::Error::Type { what, found, .. } => Detail::Type {
            what: what.to_string(),
            found: found.clone(),
        },
        sql::Error::Parameter { kind, name, .. } => Detail::Parameter(*kind, Some(name.clone())),
        sql::Error::Db(err) => Detail::Db(db_detail(err)),
        sql::Error::Stopped(_) => unreachable!("no script gives a flag"),
    }
}

/// An error's span: `None` for a variant whose span is optional and missing,
/// `Unchecked` for one that has none.
pub(super) fn span_of(err: &sql::Error) -> Option<Span> {
    match err {
        sql::Error::Parse(err) => Some(err.span),
        sql::Error::Unsupported { span, .. } | sql::Error::Parameter { span, .. } => *span,
        sql::Error::Name { span, .. }
        | sql::Error::Invalid { span, .. }
        | sql::Error::Type { span, .. }
        | sql::Error::Evaluation { span, .. } => Some(*span),
        sql::Error::Db(_) | sql::Error::Stopped(_) => None,
    }
}

/// What `@error Db` and a failed `@insert` or commit say: the `Debug` form of the
/// `tables::Error` inside, or of the rejection, or else the error's text.
pub(super) fn db_detail(err: &engine::Error) -> String {
    if let Some(inner) = tables::Error::of(err) {
        return format!("{inner:?}");
    }
    if let Some(rejection) = Rejection::of(err) {
        return format!("{rejection:?}");
    }
    err.to_string()
}

// Writing.

/// A name as `@columns` and `@insert` write it: bare if it is ASCII letters, digits
/// and `_` and does not start with a digit, else in double quotes.
pub(super) fn write_name(name: &str) -> String {
    let bare = name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if bare { name.to_string() } else { quote(name) }
}

/// `text` in double quotes, `""` for a quote.
pub(super) fn quote(text: &str) -> String {
    format!("\"{}\"", text.replace('"', "\"\""))
}

fn type_name(ty: Option<Type>) -> &'static str {
    match ty {
        None => "NULL",
        Some(Type::Integer) => "INTEGER",
        Some(Type::Real) => "REAL",
        Some(Type::Text) => "TEXT",
        Some(Type::Blob) => "BLOB",
        Some(Type::Boolean) => "BOOLEAN",
    }
}

/// A detail as `@error` writes it, or `None` for none. A detail stands on one line, so
/// a message or a name that holds a line break is left out (a `Name` keeps its kind):
/// the error is then checked by what is left.
fn write_detail(detail: &Detail) -> Option<String> {
    let breaks = |text: &str| text.contains(['\n', '\r']);
    Some(match detail {
        Detail::Message(message) if breaks(message) => return None,
        Detail::Message(message) => quote(message),
        Detail::Name(kind, Some(name)) if !breaks(name) => format!("{kind:?} {}", quote(name)),
        Detail::Name(kind, _) => format!("{kind:?}"),
        Detail::Type { what, .. } if breaks(what) => return None,
        Detail::Type { what, found } => {
            let found: Vec<&str> = found.iter().map(|t| type_name(*t)).collect();
            format!("{} {}", quote(what), found.join(", "))
        }
        Detail::Parameter(kind, Some(name)) if !breaks(name) && !name.is_empty() => {
            format!("{kind:?} {name}")
        }
        Detail::Parameter(kind, _) => format!("{kind:?}"),
        Detail::Db(text) if breaks(text) => return None,
        Detail::Db(text) => text.clone(),
    })
}

/// A rejection as `@commit <name>` writes it, `rejected` included.
pub(super) fn write_rejected(rejected: &Rejected) -> String {
    let table = |table: &TableRef| match table {
        TableRef::Catalog => "catalog".to_string(),
        TableRef::Name(name) if name == "catalog" => quote(name),
        TableRef::Name(name) => write_name(name),
        TableRef::Id(id) => format!("#{id}"),
    };
    let mut out = "rejected".to_string();
    match rejected {
        Rejected::Any => {}
        Rejected::Serialization { table: t, row } => {
            out.push_str(" serialization");
            if let Some(t) = t {
                out = format!("{out} {}", table(t));
                // The catalog's row is always 0, and not written.
                if let Some(row) = row
                    && !(*t == TableRef::Catalog && *row == 0)
                {
                    out = format!("{out} row {row}");
                }
            }
        }
        Rejected::Constraint {
            table: t,
            index,
            row,
        } => {
            out.push_str(" constraint");
            if let Some(t) = t {
                out = format!("{out} {}", table(t));
                if let Some(index) = index {
                    out = format!("{out} index {index}");
                    if let Some(row) = row {
                        out = format!("{out} row {row}");
                    }
                }
            }
        }
        Rejected::Other(reason) => out = format!("{out} {reason}"),
    }
    out
}

/// The columns of `@columns` as a script writes them, each its name and, if the
/// types are given, its type.
pub(super) fn column_items(columns: &Columns) -> Vec<String> {
    match &columns.types {
        None => columns.names.iter().map(|n| write_name(n)).collect(),
        Some(types) => columns
            .names
            .iter()
            .zip(types)
            .map(|(n, t)| format!("{} {}", write_name(n), type_name(*t)))
            .collect(),
    }
}

/// `@params`' values as a script writes them.
pub(super) fn write_params(params: &ParamValues) -> String {
    let positional = params.positional.iter().map(value::write_value);
    let named = params
        .named
        .iter()
        .map(|(name, v)| format!("{name} = {}", value::write_value(v)));
    positional.chain(named).collect::<Vec<_>>().join(", ")
}

/// `expect` as a script writes it after the statement `text`: the caret lines under
/// the statement's lines, each with the index of the line it is under, and the lines
/// that follow the statement, unindented. A row's TEXT may hold line feeds.
pub(super) fn write_expect(text: &str, expect: &Expect) -> (Vec<(usize, String)>, Vec<String>) {
    let mut carets = Vec::new();
    let mut lines = Vec::new();
    match expect {
        Expect::Nothing => {}
        Expect::Changed(n) => lines.push(format!("@changed {n}")),
        Expect::Bless => lines.push("@bless".to_string()),
        Expect::Result { columns, rows } => {
            if let Some(columns) = columns {
                lines.push(format!("@columns {}", column_items(columns).join(", ")));
            }
            match rows {
                Rows::Count(n) => lines.push(format!("@count {n}")),
                Rows::Rows { ordered, rows } => {
                    let head = if *ordered { "@rows ordered" } else { "@rows" };
                    if rows.is_empty() {
                        lines.push(format!("{head} {{}}"));
                    } else {
                        lines.push(format!("{head} {{"));
                        lines.extend(rows.iter().map(|r| format!("    {}", value::write_row(r))));
                        lines.push("}".to_string());
                    }
                }
            }
        }
        Expect::Error(error) => {
            let mut line = format!("@error {}", error.variant.name());
            if let Some(detail) = error.detail.as_ref().and_then(write_detail) {
                line.push(' ');
                line.push_str(&detail);
            }
            lines.push(line);
            match error.span {
                SpanExpect::Unchecked => {}
                SpanExpect::None => lines.push("@span none".to_string()),
                SpanExpect::At(span) => match draw_carets(text, span) {
                    Some(drawn) => carets = drawn,
                    None => lines.push(format!("@span {}..{}", span.start, span.end)),
                },
            }
        }
    }
    (carets, lines)
}

/// The statement `text` as the script writes it, its `;` included, with `expect`'s
/// caret lines under its lines and its other lines after it, indented as the
/// statement's first line is.
pub(super) fn render(text: &str, expect: &Expect) -> Vec<String> {
    let (carets, lines) = write_expect(text, expect);
    let indent = &text[..text.len() - text.trim_start_matches([' ', '\t']).len()];
    let mut out = Vec::new();
    let text_lines: Vec<&str> = text.split('\n').collect();
    for (k, line) in text_lines.iter().enumerate() {
        if k + 1 == text_lines.len() {
            out.push(format!("{line};"));
        } else {
            out.push(line.to_string());
        }
        out.extend(
            carets
                .iter()
                .filter(|(ck, _)| *ck == k)
                .map(|(_, c)| c.clone()),
        );
    }
    out.extend(lines.iter().map(|l| format!("{indent}{l}")));
    out
}

/// Rows as a script writes them.
pub(super) fn write_rows(rows: &[Row]) -> Vec<String> {
    rows.iter().map(|r| value::write_row(r)).collect()
}
