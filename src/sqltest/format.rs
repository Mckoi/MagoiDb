//! A script file as data, and its parser (`docs/sql-test-suite-plan.md`, section 3).
//!
//! A file holds comments, `setup` blocks and `test` blocks. Inside a block, a line
//! that does not begin with `@`, `^` or `#` begins a statement, which runs to the
//! first line whose last character, spaces aside, is `;`. That `;` is the script's: it
//! is cut off, and the lines before it, joined by a line feed, indentation included,
//! are what `sql::prepare` is given. The rule knows no SQL. A line of nothing but
//! spaces and `^` is a caret line, never statement text: inside a statement it marks
//! the line above it, and directly after the statement it marks the last line.
//!
//! Every step remembers its lines, so that a blessing can write it again in place
//! and touch nothing else.

use std::fmt;

use super::report;
use super::value::{self, Cursor, Row};
use crate::model::tables::{Type, Value};
use crate::sql::{NameError, ParameterError, Span};

/// A file, read.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Script {
    pub(super) setups: Vec<Setup>,
    pub(super) tests: Vec<Test>,
}

/// A `setup` block: statements and `@insert`s, each of which must succeed.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Setup {
    pub(super) name: String,
    /// The line of `setup <name> {`, from 1.
    pub(super) line: usize,
    pub(super) steps: Vec<Step>,
}

/// A `test` block.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Test {
    pub(super) name: String,
    /// The line of `test <name> {`, from 1.
    pub(super) line: usize,
    /// The line of its closing `}`, from 1.
    pub(super) end_line: usize,
    /// The setups it names with `@setup`, in order.
    pub(super) setups: Vec<String>,
    /// The reason of its `@skip`, if it has one.
    pub(super) skip: Option<String>,
    pub(super) steps: Vec<Step>,
}

/// One step of a block.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Step {
    Statement(Statement),
    Insert(Insert),
    /// `@begin <name>`.
    Begin {
        line: usize,
        name: String,
    },
    /// `@commit [<name> [rejected [<detail>]]]`: `rejected` holds what the rejection
    /// must be, `None` for a commit that must succeed.
    Commit {
        line: usize,
        name: Option<String>,
        rejected: Option<Rejected>,
    },
    /// `@rollback [<name>]`.
    Rollback {
        line: usize,
        name: Option<String>,
    },
}

impl Step {
    /// The step's first line, from 1.
    pub(super) fn line(&self) -> usize {
        match self {
            Step::Statement(s) => s.line,
            Step::Insert(i) => i.line,
            Step::Begin { line, .. } | Step::Commit { line, .. } | Step::Rollback { line, .. } => {
                *line
            }
        }
    }
}

/// A statement and what it must give.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Statement {
    /// Its first line, from 1.
    pub(super) line: usize,
    /// What `sql::prepare` is given.
    pub(super) text: String,
    /// Its `@params`.
    pub(super) params: Option<ParamValues>,
    /// `@parse`: prepared and not run.
    pub(super) parse_only: bool,
    /// Its `@in`.
    pub(super) tx: Option<String>,
    pub(super) expect: Expect,
    pub(super) place: Place,
}

/// Where a statement and its expectation are in the file, for a blessing.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Place {
    /// The index of its first line.
    pub(super) start: usize,
    /// The index of each line of its text, caret lines left out.
    pub(super) text_lines: Vec<usize>,
    /// The index of the first line after its expectation, or after its last line and
    /// any caret line under it if it has none.
    pub(super) end: usize,
    /// The indentation of its first line.
    pub(super) indent: String,
}

/// The values of a statement's parameters.
#[derive(Debug, Clone, PartialEq, Default)]
pub(super) struct ParamValues {
    pub(super) positional: Vec<Value>,
    /// Each name with its prefix (`:a`).
    pub(super) named: Vec<(String, Value)>,
}

/// `@insert <table> { rows }`.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Insert {
    pub(super) line: usize,
    /// The table's stored name.
    pub(super) table: String,
    pub(super) rows: Vec<Row>,
    /// Its `@in`.
    pub(super) tx: Option<String>,
}

/// What a statement must give.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Expect {
    /// It succeeds and returns no columns.
    Nothing,
    /// `@changed <n>`: it returns no columns, and changed `n` rows.
    Changed(u64),
    /// It returns these columns, if given, and these rows.
    Result {
        columns: Option<Columns>,
        rows: Rows,
    },
    /// It fails with this error.
    Error(ErrorExpect),
    /// Never passes: the runner writes what it gave in its place.
    Bless,
}

/// `@rows` or `@count`.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Rows {
    /// Exactly these rows, in order if `ordered`.
    Rows { ordered: bool, rows: Vec<Row> },
    /// This many rows.
    Count(usize),
}

/// `@columns`: the names, and the types if given (`None` for a column with no type).
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Columns {
    pub(super) names: Vec<String>,
    pub(super) types: Option<Vec<Option<Type>>>,
}

/// `@error <Variant> [<detail>]`, and the span from its carets or `@span`.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ErrorExpect {
    pub(super) variant: Variant,
    pub(super) detail: Option<Detail>,
    pub(super) span: SpanExpect,
}

/// A variant of `sql::Error`, by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Variant {
    Parse,
    Unsupported,
    Name,
    Invalid,
    Type,
    Evaluation,
    Parameter,
    Db,
}

impl Variant {
    pub(super) const ALL: [Variant; 8] = [
        Variant::Parse,
        Variant::Unsupported,
        Variant::Name,
        Variant::Invalid,
        Variant::Type,
        Variant::Evaluation,
        Variant::Parameter,
        Variant::Db,
    ];

    pub(super) fn name(self) -> &'static str {
        match self {
            Variant::Parse => "Parse",
            Variant::Unsupported => "Unsupported",
            Variant::Name => "Name",
            Variant::Invalid => "Invalid",
            Variant::Type => "Type",
            Variant::Evaluation => "Evaluation",
            Variant::Parameter => "Parameter",
            Variant::Db => "Db",
        }
    }
}

/// An error's detail, in its variant's form.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Detail {
    /// `Parse`'s message, or the `what` of `Unsupported`, `Invalid` and `Evaluation`.
    Message(String),
    /// `Name`: the kind, and the name as written if given.
    Name(NameError, Option<String>),
    /// `Type`: the `what`, and the types found, `None` for an untyped NULL.
    Type {
        what: String,
        found: Vec<Option<Type>>,
    },
    /// `Parameter`: the kind, and the parameter as numbered or named if given.
    Parameter(ParameterError, Option<String>),
    /// `Db`: the `Debug` form of the `tables::Error` inside, or of a rejection, or the
    /// error's text.
    Db(String),
}

/// What an error's span must be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SpanExpect {
    /// Not checked: no carets and no `@span`.
    Unchecked,
    /// `@span none`: the error has none.
    None,
    /// The span drawn by carets or given by `@span <start>..<end>`.
    At(Span),
}

/// What `@commit <name> rejected [<detail>]` expects of the rejection. Each part may be
/// left out from the right, and is then not checked: `serialization t` is any
/// serialization failure of `t`, a row or the table itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Rejected {
    /// `rejected` alone: any rejection.
    Any,
    /// `serialization [<table> [row <id>]]`: `tables::Rejection::Serialization`. The
    /// catalog's row, always 0, is not written.
    Serialization {
        table: Option<TableRef>,
        row: Option<u64>,
    },
    /// `constraint [<table> [index <id> [row <id>]]]`: `tables::Rejection::Constraint`.
    Constraint {
        table: Option<TableRef>,
        index: Option<u16>,
        row: Option<u64>,
    },
    /// Another rejection: the `Debug` form of its `CommitRejection` (`Stale`,
    /// `Conflict([])`), the rest of the line.
    Other(String),
}

/// A table in a rejection's detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TableRef {
    /// `catalog`, bare: table 0. A table named `catalog` is written `"catalog"`.
    Catalog,
    /// A table by its name, bare or in double quotes.
    Name(String),
    /// `#<id>`: a table with no name in the transaction's base or on the head.
    Id(u32),
}

/// The kinds of `ParameterError`, by name.
pub(super) const PARAMETER_ERRORS: [ParameterError; 2] =
    [ParameterError::NoValue, ParameterError::Unused];

/// The kinds of `NameError`, by name.
pub(super) const NAME_ERRORS: [NameError; 10] = [
    NameError::NoTable,
    NameError::TableExists,
    NameError::NoIndex,
    NameError::IndexExists,
    NameError::NoColumn,
    NameError::DuplicateColumn,
    NameError::NoCollation,
    NameError::NoSchema,
    NameError::NoFunction,
    NameError::Ambiguous,
];

/// A file that does not read as a script: the line, from 1, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FormatError {
    pub(super) line: usize,
    pub(super) message: String,
}

impl fmt::Display for FormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

/// A file's lines, each with its ending (`"\r\n"`, `"\n"`, or `""` for a last line
/// with none): joined back, they are the file byte for byte.
pub(super) fn split_lines(text: &str) -> Vec<(&str, &str)> {
    text.split_inclusive('\n')
        .map(|line| {
            if let Some(content) = line.strip_suffix("\r\n") {
                (content, "\r\n")
            } else if let Some(content) = line.strip_suffix('\n') {
                (content, "\n")
            } else {
                (line, "")
            }
        })
        .collect()
}

/// Whether `line` is a caret line: nothing but spaces and `^`, and at least one `^`.
pub(super) fn is_caret_line(line: &str) -> bool {
    line.contains('^') && line.chars().all(|c| c == ' ' || c == '^')
}

/// Refuses a line that begins with `^` and is not a caret line (a tab before the
/// carets, say), which would otherwise be read as statement text.
fn check_caret_like(line: &str, number: usize) -> Result<(), FormatError> {
    if line.trim_start().starts_with('^') && !is_caret_line(line) {
        return err(
            number,
            "a line that begins with `^` is a caret line, of nothing but spaces and `^`: \
             no tabs and nothing after the carets",
        );
    }
    Ok(())
}

/// Reads a file.
pub(super) fn parse(text: &str) -> Result<Script, FormatError> {
    let lines: Vec<&str> = split_lines(text).into_iter().map(|(c, _)| c).collect();
    Parser {
        lines: &lines,
        at: 0,
    }
    .script()
}

struct Parser<'a> {
    lines: &'a [&'a str],
    /// The index of the next line.
    at: usize,
}

/// The directives before a statement, waiting for it.
#[derive(Default)]
struct Pending {
    /// The line of the first, from 1.
    line: usize,
    params: Option<ParamValues>,
    parse_only: bool,
    tx: Option<String>,
}

impl Pending {
    fn is_empty(&self) -> bool {
        self.params.is_none() && !self.parse_only && self.tx.is_none()
    }

    fn note(&mut self, line: usize) {
        if self.is_empty() {
            self.line = line;
        }
    }
}

/// The expectations read after a statement, before they are checked as a whole.
#[derive(Default)]
struct Parts {
    rows: Option<Rows>,
    changed: Option<u64>,
    columns: Option<Columns>,
    error: Option<(Variant, Option<Detail>)>,
    span: Option<SpanExpect>,
    bless: bool,
}

fn err<T>(line: usize, message: impl Into<String>) -> Result<T, FormatError> {
    Err(FormatError {
        line,
        message: message.into(),
    })
}

/// A directive's name (`@rows`) and the rest of its line, trimmed.
fn split_directive(t: &str) -> (&str, &str) {
    match t.find([' ', '\t']) {
        Some(i) => (&t[..i], t[i..].trim()),
        None => (t, ""),
    }
}

/// Whether `name` is a block's or a transaction's name: letters, digits, `_`, `-`.
fn is_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

impl<'a> Parser<'a> {
    fn script(&mut self) -> Result<Script, FormatError> {
        let mut setups: Vec<Setup> = Vec::new();
        let mut tests: Vec<Test> = Vec::new();
        let mut uses: Vec<(String, usize)> = Vec::new();
        let mut skip: Option<String> = None;
        let mut pending_line = 0;
        while self.at < self.lines.len() {
            let line = self.at + 1;
            let t = self.lines[self.at].trim();
            if t.is_empty() || t.starts_with('#') {
                self.at += 1;
                continue;
            }
            if t.starts_with('@') {
                let (name, rest) = split_directive(t);
                match name {
                    "@setup" => {
                        if !is_name(rest) {
                            return err(line, format!("not a setup's name: `{rest}`"));
                        }
                        uses.push((rest.to_string(), line));
                    }
                    "@skip" => {
                        if skip.is_some() {
                            return err(line, "a second `@skip`");
                        }
                        skip = Some(
                            quoted_reason(rest).map_err(|m| FormatError { line, message: m })?,
                        );
                    }
                    _ => {
                        return err(
                            line,
                            format!(
                                "`{name}` outside a block: only `@setup` and `@skip`, before a test"
                            ),
                        );
                    }
                }
                if pending_line == 0 {
                    pending_line = line;
                }
                self.at += 1;
                continue;
            }
            let (word, rest) = split_directive(t);
            let name = block_header(rest).ok_or_else(|| FormatError {
                line,
                message: format!("expected `{word} <name> {{`, found `{t}`"),
            });
            match word {
                "setup" => {
                    let name = name?;
                    if pending_line != 0 {
                        return err(pending_line, "`@setup` and `@skip` go before a test");
                    }
                    if setups.iter().any(|s| s.name == name) {
                        return err(line, format!("a second setup `{name}`"));
                    }
                    self.at += 1;
                    let (steps, _) = self.block(true, line)?;
                    setups.push(Setup { name, line, steps });
                }
                "test" => {
                    let name = name?;
                    if tests.iter().any(|t| t.name == name) {
                        return err(line, format!("a second test `{name}`"));
                    }
                    self.at += 1;
                    let (steps, end_line) = self.block(false, line)?;
                    check_named(&steps)?;
                    let blessed =
                        |s: &Step| matches!(s, Step::Statement(s) if s.expect == Expect::Bless);
                    if skip.is_some() && steps.iter().any(blessed) {
                        return err(
                            line,
                            "a skipped test holds `@bless`, which no run blesses: take the \
                             `@skip` off to bless it",
                        );
                    }
                    tests.push(Test {
                        name,
                        line,
                        end_line,
                        setups: uses.drain(..).map(|(name, _)| name).collect(),
                        skip: skip.take(),
                        steps,
                    });
                    pending_line = 0;
                }
                _ => {
                    return err(
                        line,
                        format!(
                            "expected `setup`, `test`, `@setup`, `@skip` or a comment, found `{t}`"
                        ),
                    );
                }
            }
        }
        if pending_line != 0 {
            return err(pending_line, "`@setup` or `@skip` with no test after it");
        }
        for test in &tests {
            for name in &test.setups {
                if !setups.iter().any(|s| &s.name == name) {
                    return err(
                        test.line,
                        format!("the test `{}` names no setup `{name}`", test.name),
                    );
                }
            }
        }
        Ok(Script { setups, tests })
    }

    /// The steps of a block whose header is at line `header`, up to its `}`, and the
    /// line of that `}`.
    fn block(&mut self, setup: bool, header: usize) -> Result<(Vec<Step>, usize), FormatError> {
        let mut steps = Vec::new();
        let mut pending = Pending::default();
        loop {
            let Some(raw) = self.lines.get(self.at) else {
                return err(header, "a block not closed with `}`");
            };
            let line = self.at + 1;
            let t = raw.trim();
            if t == "}" {
                if !pending.is_empty() {
                    return err(pending.line, "a directive with no statement after it");
                }
                self.at += 1;
                return Ok((steps, line));
            }
            if t.is_empty() || t.starts_with('#') {
                self.at += 1;
                continue;
            }
            check_caret_like(raw, line)?;
            if is_caret_line(raw) {
                return err(line, "a caret line with no statement above it");
            }
            if !t.starts_with('@') {
                let statement = self.statement(std::mem::take(&mut pending), setup)?;
                steps.push(Step::Statement(statement));
                continue;
            }
            let (name, rest) = split_directive(t);
            let in_setup = |what: &str| err(line, format!("{what} in a setup"));
            match name {
                "@params" => {
                    if pending.params.is_some() {
                        return err(line, "a second `@params` for one statement");
                    }
                    pending.note(line);
                    let params = read_params(rest).map_err(|m| FormatError { line, message: m })?;
                    pending.params = Some(params);
                    self.at += 1;
                }
                "@parse" => {
                    if setup {
                        return in_setup("`@parse`");
                    }
                    if !rest.is_empty() {
                        return err(line, "`@parse` takes nothing");
                    }
                    pending.note(line);
                    pending.parse_only = true;
                    self.at += 1;
                }
                "@in" => {
                    if setup {
                        return in_setup("`@in`");
                    }
                    if !is_name(rest) {
                        return err(line, format!("not a transaction's name: `{rest}`"));
                    }
                    if pending.tx.is_some() {
                        return err(line, "a second `@in` for one step");
                    }
                    pending.note(line);
                    pending.tx = Some(rest.to_string());
                    self.at += 1;
                }
                "@insert" => {
                    if pending.params.is_some() || pending.parse_only {
                        return err(pending.line, "`@params` or `@parse` before an `@insert`");
                    }
                    let tx = pending.tx.take();
                    let (table, rows) = self.insert(rest)?;
                    steps.push(Step::Insert(Insert {
                        line,
                        table,
                        rows,
                        tx,
                    }));
                }
                "@begin" | "@commit" | "@rollback" => {
                    if setup {
                        return in_setup(&format!("`{name}`"));
                    }
                    if !pending.is_empty() {
                        return err(
                            pending.line,
                            format!("a directive for a statement before `{name}`"),
                        );
                    }
                    steps.push(transaction_step(name, rest, line)?);
                    self.at += 1;
                }
                "@rows" | "@count" | "@changed" | "@columns" | "@error" | "@span" | "@bless" => {
                    return err(
                        line,
                        format!("`{name}`, an expectation with no statement directly above it"),
                    );
                }
                "@setup" | "@skip" => {
                    return err(line, format!("`{name}` goes before a test, outside it"));
                }
                _ => return err(line, format!("no directive `{name}`")),
            }
        }
    }

    /// A statement from the line at `self.at`, its caret lines and its expectation.
    fn statement(&mut self, pending: Pending, setup: bool) -> Result<Statement, FormatError> {
        let lines = self.lines;
        let start = self.at;
        let line = start + 1;
        let first = lines[start];
        let indent = first[..first.len() - first.trim_start().len()].to_string();
        let mut text_lines = Vec::new();
        let mut texts: Vec<&str> = Vec::new();
        // Each caret line: the index of the text line it marks, and the line.
        let mut marks: Vec<(usize, &'a str)> = Vec::new();
        loop {
            let Some(&raw) = lines.get(self.at) else {
                return err(line, "a statement with no line ending in `;`");
            };
            // The rule knows no SQL, so a statement without its `;` would run on through
            // the `}` of its block and into the next; no SQL is a `}` alone.
            if self.at > start && raw.trim() == "}" {
                return err(
                    line,
                    "a statement with no line ending in `;` before the `}` of its block",
                );
            }
            check_caret_like(raw, self.at + 1)?;
            if is_caret_line(raw) {
                self.mark(&mut marks, texts.len() - 1, raw)?;
                continue;
            }
            text_lines.push(self.at);
            self.at += 1;
            let trimmed = raw.trim_end();
            if let Some(text) = trimmed.strip_suffix(';') {
                texts.push(text);
                break;
            }
            texts.push(raw);
        }
        while let Some(&raw) = lines.get(self.at) {
            check_caret_like(raw, self.at + 1)?;
            if !is_caret_line(raw) {
                break;
            }
            self.mark(&mut marks, texts.len() - 1, raw)?;
        }
        let text = texts.join("\n");
        let parts = self.parts()?;
        let end = self.at;
        let expect = expect_of(parts, &text, &marks, line, setup)?;
        if pending.parse_only {
            if pending.params.is_some() {
                return err(
                    pending.line,
                    "`@params` on a `@parse` statement, which does not run",
                );
            }
            if pending.tx.is_some() {
                return err(
                    pending.line,
                    "`@in` on a `@parse` statement, which does not run",
                );
            }
            let parse_error = matches!(&expect, Expect::Error(e) if e.variant == Variant::Parse);
            if !matches!(expect, Expect::Nothing | Expect::Bless) && !parse_error {
                return err(
                    line,
                    "a `@parse` statement expects nothing, `@error Parse` or `@bless`",
                );
            }
        }
        Ok(Statement {
            line,
            text,
            params: pending.params,
            parse_only: pending.parse_only,
            tx: pending.tx,
            expect,
            place: Place {
                start,
                text_lines,
                end,
                indent,
            },
        })
    }

    /// Takes the caret line at `self.at`, which marks text line `under`.
    fn mark(
        &mut self,
        marks: &mut Vec<(usize, &'a str)>,
        under: usize,
        raw: &'a str,
    ) -> Result<(), FormatError> {
        if marks.last().is_some_and(|m| m.0 == under) {
            return err(self.at + 1, "a second caret line under one line");
        }
        marks.push((under, raw));
        self.at += 1;
        Ok(())
    }

    /// The expectation lines from `self.at`, each directly after the one before.
    fn parts(&mut self) -> Result<Parts, FormatError> {
        let mut parts = Parts::default();
        while let Some(raw) = self.lines.get(self.at) {
            let line = self.at + 1;
            let t = raw.trim();
            if !t.starts_with('@') {
                break;
            }
            let (name, rest) = split_directive(t);
            let twice = || err(line, format!("two expectations: a second `{name}`"));
            let bad = |m: String| FormatError { line, message: m };
            match name {
                "@rows" => {
                    if parts.rows.is_some() {
                        return twice();
                    }
                    let (ordered, open) = match rest.strip_prefix("ordered") {
                        Some(open) => (true, open.trim()),
                        None => (false, rest),
                    };
                    let rows = self.rows_body(open, "@rows")?;
                    parts.rows = Some(Rows::Rows { ordered, rows });
                    continue;
                }
                "@count" => {
                    if parts.rows.is_some() {
                        return twice();
                    }
                    let n = rest
                        .parse::<usize>()
                        .map_err(|_| bad(format!("not a count: `{rest}`")))?;
                    parts.rows = Some(Rows::Count(n));
                }
                "@changed" => {
                    if parts.changed.is_some() {
                        return twice();
                    }
                    let n = rest
                        .parse::<u64>()
                        .map_err(|_| bad(format!("not a count of rows: `{rest}`")))?;
                    parts.changed = Some(n);
                }
                "@columns" => {
                    if parts.columns.is_some() {
                        return twice();
                    }
                    parts.columns = Some(read_columns(rest).map_err(bad)?);
                }
                "@error" => {
                    if parts.error.is_some() {
                        return twice();
                    }
                    parts.error = Some(read_error(rest).map_err(bad)?);
                }
                "@span" => {
                    if parts.span.is_some() {
                        return twice();
                    }
                    parts.span = Some(read_span(rest).map_err(bad)?);
                }
                "@bless" => {
                    if parts.bless {
                        return twice();
                    }
                    if !rest.is_empty() {
                        return err(line, "`@bless` takes nothing");
                    }
                    parts.bless = true;
                }
                _ => break,
            }
            self.at += 1;
        }
        Ok(parts)
    }

    /// The rows of a block opened by `open` (`{`, or `{}` for none) on line `self.at`,
    /// up to its `}`, after which `self.at` is left.
    fn rows_body(&mut self, open: &str, what: &str) -> Result<Vec<Row>, FormatError> {
        let header = self.at + 1;
        match open {
            "{}" => {
                self.at += 1;
                return Ok(Vec::new());
            }
            "{" => {}
            _ => {
                return err(
                    header,
                    format!("expected `{what} {{` at the end of the line"),
                );
            }
        }
        self.at += 1;
        let mut rows = Vec::new();
        loop {
            let Some(raw) = self.lines.get(self.at) else {
                return err(header, format!("`{what}` not closed with `}}`"));
            };
            let t = raw.trim();
            if t == "}" {
                self.at += 1;
                return Ok(rows);
            }
            if t.is_empty() || t.starts_with('#') {
                self.at += 1;
                continue;
            }
            let mut c = Cursor::new(self.lines, self.at);
            let row = value::read_row(&mut c).map_err(|m| FormatError {
                line: c.line + 1,
                message: format!("not a row: {m}"),
            })?;
            rows.push(row);
            self.at = c.line + 1;
        }
    }

    /// `@insert <table> {` and its rows.
    fn insert(&mut self, rest: &str) -> Result<(String, Vec<Row>), FormatError> {
        let line = self.at + 1;
        let lines = [rest];
        let mut c = Cursor::new(&lines, 0);
        c.skip_spaces();
        let table = read_name(&mut c).map_err(|m| FormatError { line, message: m })?;
        c.skip_spaces();
        let open = c.take_rest().trim();
        let rows = self.rows_body(open, "@insert <table>")?;
        Ok((table, rows))
    }
}

/// `<name> {` of a block's header: its name.
fn block_header(rest: &str) -> Option<String> {
    let name = rest.strip_suffix('{')?.trim();
    is_name(name).then(|| name.to_string())
}

/// `@skip "reason"`: the reason.
fn quoted_reason(rest: &str) -> Result<String, String> {
    let lines = [rest];
    let mut c = Cursor::new(&lines, 0);
    if !rest.starts_with('"') {
        return Err("`@skip` takes a reason in double quotes".to_string());
    }
    let reason = c.quoted('"')?;
    if !c.at_end() {
        return Err("more after the reason".to_string());
    }
    Ok(reason)
}

/// `@begin`, `@commit` or `@rollback` and the rest of its line.
fn transaction_step(name: &str, rest: &str, line: usize) -> Result<Step, FormatError> {
    let (tx, after) = split_directive(rest);
    let tx = (!tx.is_empty()).then(|| tx.to_string());
    if let Some(tx) = &tx
        && (!is_name(tx) || tx == "rejected")
    {
        return err(line, format!("not a transaction's name: `{tx}`"));
    }
    match name {
        "@begin" => {
            let Some(tx) = tx else {
                return err(line, "`@begin` takes a transaction's name");
            };
            if !after.is_empty() {
                return err(line, "more after `@begin <name>`");
            }
            Ok(Step::Begin { line, name: tx })
        }
        "@rollback" => {
            if !after.is_empty() {
                return err(line, "more after `@rollback <name>`");
            }
            Ok(Step::Rollback { line, name: tx })
        }
        _ => {
            let rejected = if after.is_empty() {
                None
            } else {
                let (word, detail) = split_directive(after);
                if word != "rejected" {
                    return err(
                        line,
                        format!("expected `rejected` after `@commit <name>`, found `{word}`"),
                    );
                }
                Some(read_rejected(detail).map_err(|m| FormatError { line, message: m })?)
            };
            Ok(Step::Commit {
                line,
                name: tx,
                rejected,
            })
        }
    }
}

/// The detail after `rejected`.
fn read_rejected(detail: &str) -> Result<Rejected, String> {
    if detail.is_empty() {
        return Ok(Rejected::Any);
    }
    let lines = [detail];
    let mut c = Cursor::new(&lines, 0);
    let kind = c.name_chars();
    let rejected = match kind {
        "serialization" => {
            let table = read_table_ref(&mut c)?;
            let row = match table {
                Some(_) => read_number_after(&mut c, "row")?,
                None => None,
            };
            Rejected::Serialization { table, row }
        }
        "constraint" => {
            let table = read_table_ref(&mut c)?;
            let index = match table {
                Some(_) => read_number_after(&mut c, "index")?,
                None => None,
            };
            let row = match index {
                Some(_) => read_number_after(&mut c, "row")?,
                None => None,
            };
            Rejected::Constraint {
                table,
                index: index
                    .map(|i| u16::try_from(i).map_err(|_| format!("not an index's id: `{i}`")))
                    .transpose()?,
                row,
            }
        }
        _ if kind.starts_with(|c: char| c.is_ascii_uppercase()) => {
            return Ok(Rejected::Other(detail.to_string()));
        }
        _ => {
            return Err(format!(
                "expected `serialization`, `constraint` or the `Debug` form of a rejection \
                 (`Stale`) after `rejected`, found `{detail}`"
            ));
        }
    };
    if !c.at_end() {
        return Err(format!(
            "more after the rejection's detail: `{}`",
            c.take_rest()
        ));
    }
    Ok(rejected)
}

/// A table of a rejection's detail, if one is next: `catalog`, a name, or `#<id>`.
fn read_table_ref(c: &mut Cursor) -> Result<Option<TableRef>, String> {
    if c.at_end() {
        return Ok(None);
    }
    if c.eat('#') {
        let digits = c.name_chars();
        let id = digits
            .parse()
            .map_err(|_| format!("not a table's id: `#{digits}`"))?;
        return Ok(Some(TableRef::Id(id)));
    }
    if c.peek_is('"') {
        return Ok(Some(TableRef::Name(c.quoted('"')?)));
    }
    let name = read_name(c)?;
    Ok(Some(if name == "catalog" {
        TableRef::Catalog
    } else {
        TableRef::Name(name)
    }))
}

/// `<word> <number>`, if anything is next.
fn read_number_after(c: &mut Cursor, word: &str) -> Result<Option<u64>, String> {
    if c.at_end() {
        return Ok(None);
    }
    let found = c.name_chars();
    if found != word {
        return Err(format!(
            "expected `{word}` in the rejection's detail, found `{found}{}`",
            c.take_rest()
        ));
    }
    c.skip_spaces();
    let digits = c.name_chars();
    let n = digits
        .parse()
        .map_err(|_| format!("not a number after `{word}`: `{digits}`"))?;
    Ok(Some(n))
}

/// The named transactions of a test, step by step, as it is read: a name is begun once
/// until it is ended; `@in`, `@commit <name>` and `@rollback <name>` name one that is
/// open; and none is open at the end. A test runs its steps in order, so each of these
/// is known before it runs.
fn check_named(steps: &[Step]) -> Result<(), FormatError> {
    // Each open transaction, with the line of its `@begin`.
    let mut open: Vec<(&str, usize)> = Vec::new();
    let not_open = |line: usize, what: &str, name: &str| {
        err(
            line,
            format!("{what}, and no transaction `{name}` is open: `@begin {name}` first"),
        )
    };
    for step in steps {
        match step {
            Step::Begin { line, name } => {
                if open.iter().any(|(n, _)| n == name) {
                    return err(
                        *line,
                        format!(
                            "`@begin {name}`, and `{name}` is open: commit or roll it back first"
                        ),
                    );
                }
                open.push((name, *line));
            }
            Step::Commit {
                line,
                name: Some(name),
                ..
            }
            | Step::Rollback {
                line,
                name: Some(name),
            } => match open.iter().position(|(n, _)| n == name) {
                Some(i) => {
                    open.remove(i);
                }
                None => {
                    let what = if matches!(step, Step::Commit { .. }) {
                        "@commit"
                    } else {
                        "@rollback"
                    };
                    return not_open(*line, &format!("`{what} {name}`"), name);
                }
            },
            Step::Statement(Statement {
                line, tx: Some(tx), ..
            })
            | Step::Insert(Insert {
                line, tx: Some(tx), ..
            }) if !open.iter().any(|(n, _)| n == tx) => {
                return not_open(*line, &format!("`@in {tx}`"), tx);
            }
            _ => {}
        }
    }
    match open.first() {
        Some((name, line)) => err(
            *line,
            format!(
                "the transaction `{name}`, begun here, is still open at the end of its test: \
                 `@commit {name}` or `@rollback {name}`"
            ),
        ),
        None => Ok(()),
    }
}

/// A name as `@columns` and `@insert` write it: bare (ASCII letters, digits and `_`)
/// or in double quotes, `""` for a quote.
fn read_name(c: &mut Cursor) -> Result<String, String> {
    if c.peek_is('"') {
        return c.quoted('"');
    }
    let name = c.name_chars();
    if name.is_empty() {
        return Err("a name missing".to_string());
    }
    if name.starts_with(|c: char| c.is_ascii_digit()) {
        return Err(format!(
            "a name that starts with a digit is written in double quotes: `\"{name}\"`"
        ));
    }
    Ok(name.to_string())
}

/// `@columns <name> [<type>], ...`.
fn read_columns(rest: &str) -> Result<Columns, String> {
    let lines = [rest];
    let mut c = Cursor::new(&lines, 0);
    let mut names = Vec::new();
    let mut types = Vec::new();
    loop {
        names.push(read_name(&mut c)?);
        c.skip_spaces();
        let word = c.name_chars();
        types.push(if word.is_empty() {
            None
        } else {
            Some(read_type(word)?)
        });
        if c.at_end() {
            break;
        }
        if !c.eat(',') {
            return Err(format!(
                "expected `,` after a column, found `{}`",
                c.take_rest()
            ));
        }
    }
    let given = types.iter().filter(|t| t.is_some()).count();
    let types = match given {
        0 => None,
        n if n == types.len() => Some(types.into_iter().map(Option::unwrap).collect()),
        _ => return Err("a type for some columns and not others: all or none".to_string()),
    };
    Ok(Columns { names, types })
}

/// A column's type as `@columns` writes it: one of the five, or `NULL` for none.
fn read_type(word: &str) -> Result<Option<Type>, String> {
    Ok(Some(match word.to_ascii_uppercase().as_str() {
        "INTEGER" => Type::Integer,
        "REAL" => Type::Real,
        "TEXT" => Type::Text,
        "BLOB" => Type::Blob,
        "BOOLEAN" => Type::Boolean,
        "NULL" => return Ok(None),
        _ => return Err(format!("not a type: `{word}`")),
    }))
}

/// `@error <Variant> [<detail>]`.
fn read_error(rest: &str) -> Result<(Variant, Option<Detail>), String> {
    let (name, rest) = split_directive(rest);
    let variant = Variant::ALL
        .into_iter()
        .find(|v| v.name() == name)
        .ok_or_else(|| format!("not a variant of `sql::Error`: `{name}`"))?;
    if rest.is_empty() {
        return Ok((variant, None));
    }
    let lines = [rest];
    let mut c = Cursor::new(&lines, 0);
    let detail = match variant {
        Variant::Parse | Variant::Unsupported | Variant::Invalid | Variant::Evaluation => {
            if !rest.starts_with('"') {
                return Err(format!("`{name}`'s detail is in double quotes"));
            }
            Detail::Message(c.quoted('"')?)
        }
        Variant::Name => {
            let kind = c.name_chars();
            let kind = NAME_ERRORS
                .into_iter()
                .find(|k| format!("{k:?}") == kind)
                .ok_or_else(|| format!("not a `NameError`: `{kind}`"))?;
            let name = if c.at_end() {
                None
            } else if c.peek_is('"') {
                Some(c.quoted('"')?)
            } else {
                return Err("the name is in double quotes".to_string());
            };
            Detail::Name(kind, name)
        }
        Variant::Type => {
            if !rest.starts_with('"') {
                return Err(
                    "`Type`'s detail is its `what` in double quotes, then the types".to_string(),
                );
            }
            let what = c.quoted('"')?;
            let mut found = Vec::new();
            loop {
                c.skip_spaces();
                let word = c.name_chars();
                if word.is_empty() {
                    return Err(
                        "`Type`'s detail ends with the types found, `NULL` for none".to_string()
                    );
                }
                found.push(read_type(word)?);
                if c.at_end() {
                    break;
                }
                if !c.eat(',') {
                    return Err(format!(
                        "expected `,` after a type, found `{}`",
                        c.take_rest()
                    ));
                }
            }
            Detail::Type { what, found }
        }
        Variant::Parameter => {
            let kind = c.name_chars();
            let kind = PARAMETER_ERRORS
                .into_iter()
                .find(|k| format!("{k:?}") == kind)
                .ok_or_else(|| format!("not a `ParameterError`: `{kind}`"))?;
            c.skip_spaces();
            let name = c.take_rest().trim_end();
            Detail::Parameter(kind, (!name.is_empty()).then(|| name.to_string()))
        }
        Variant::Db => Detail::Db(c.take_rest().to_string()),
    };
    if !c.at_end() {
        return Err(format!("more after the detail: `{}`", c.take_rest()));
    }
    Ok((variant, Some(detail)))
}

/// `@span none` or `@span <start>..<end>`.
fn read_span(rest: &str) -> Result<SpanExpect, String> {
    if rest == "none" {
        return Ok(SpanExpect::None);
    }
    let bad = || format!("expected `@span none` or `@span <start>..<end>`, found `@span {rest}`");
    let (start, end) = rest.split_once("..").ok_or_else(bad)?;
    let start = start.parse().map_err(|_| bad())?;
    let end = end.parse().map_err(|_| bad())?;
    if start > end {
        return Err(bad());
    }
    Ok(SpanExpect::At(Span::new(start, end)))
}

/// `@params <value>, ..., <name> = <value>, ...`.
fn read_params(rest: &str) -> Result<ParamValues, String> {
    let lines = [rest];
    let mut c = Cursor::new(&lines, 0);
    let mut params = ParamValues::default();
    if c.at_end() {
        return Err("`@params` with no values".to_string());
    }
    loop {
        c.skip_spaces();
        if let Some(prefix) = [':', '@', '$'].into_iter().find(|&p| c.eat(p)) {
            let name = c.name_chars();
            if name.is_empty() {
                return Err(format!("a parameter's name missing after `{prefix}`"));
            }
            let name = format!("{prefix}{name}");
            if !c.eat('=') {
                return Err(format!("expected `=` after `{name}`"));
            }
            let value = value::read_value(&mut c)?;
            if params.named.iter().any(|(n, _)| *n == name) {
                return Err(format!("a second value for `{name}`"));
            }
            params.named.push((name, value));
        } else {
            if !params.named.is_empty() {
                return Err("a positional value after a named one".to_string());
            }
            params.positional.push(value::read_value(&mut c)?);
        }
        if c.at_end() {
            return Ok(params);
        }
        if !c.eat(',') {
            return Err(format!(
                "expected `,` after a value, found `{}`",
                c.take_rest()
            ));
        }
    }
}

/// The expectation the parts make, with the span its caret lines draw, checked as a
/// whole.
fn expect_of(
    parts: Parts,
    text: &str,
    marks: &[(usize, &str)],
    line: usize,
    setup: bool,
) -> Result<Expect, FormatError> {
    let bad = |m: &str| err(line, m.to_string());
    let has_rows = parts.rows.is_some() || parts.columns.is_some();
    let has_error = parts.error.is_some() || parts.span.is_some();
    let changed = parts.changed.is_some();
    if setup && (has_rows || has_error || changed || parts.bless || !marks.is_empty()) {
        return bad("a statement of a setup has no expectation: it must succeed");
    }
    if parts.bless {
        if has_rows || has_error || changed || !marks.is_empty() {
            return bad("`@bless` stands alone, with no other expectation and no carets");
        }
        return Ok(Expect::Bless);
    }
    if has_rows && has_error {
        return bad("two expectations: rows and an error");
    }
    if changed && (has_rows || has_error) {
        return bad("two expectations: `@changed` and rows or an error");
    }
    if !has_error && !marks.is_empty() {
        return bad("carets with no `@error`");
    }
    if has_error {
        let Some((variant, detail)) = parts.error else {
            return bad("`@span` with no `@error`");
        };
        let span = match (parts.span, marks.is_empty()) {
            (Some(_), false) => return bad("carets and `@span` both"),
            (Some(span), true) => span,
            (None, true) => SpanExpect::Unchecked,
            (None, false) => {
                let span = report::read_carets(text, marks)
                    .map_err(|m| FormatError { line, message: m })?;
                SpanExpect::At(span)
            }
        };
        if variant == Variant::Db && matches!(span, SpanExpect::At(_)) {
            return bad("`Db` errors have no span: no carets, and no `@span` but `@span none`");
        }
        return Ok(Expect::Error(ErrorExpect {
            variant,
            detail,
            span,
        }));
    }
    match (parts.rows, parts.changed) {
        (Some(rows), _) => Ok(Expect::Result {
            columns: parts.columns,
            rows,
        }),
        (None, _) if parts.columns.is_some() => bad("`@columns` needs `@rows` or `@count`"),
        (None, Some(n)) => Ok(Expect::Changed(n)),
        (None, None) => Ok(Expect::Nothing),
    }
}
