//! A SQL shell over a system in a directory: it opens the system in DIR, making a new
//! one if DIR is missing or empty, and runs statements through `db::sql` on a `tables`
//! partition of it, each in a transaction of its own, committed when it succeeds.
//!
//! ```text
//! sql DIR [--partition NAME] [STATEMENT ...]
//! ```
//!
//! Each STATEMENT argument is one statement, run in order, and the first that fails
//! ends the run. With none, statements are read from standard input, each ended by a
//! line that ends in `;`; a line of `--` before a statement is passed over. At a
//! terminal it is a shell: a prompt, and a failure does not end the session; from a
//! pipe or a file, the first failure ends the run.
//!
//! A line or an argument that starts with `\` is a command of the shell, not SQL:
//! `\help` prints what the shell takes, and `\exit` and `\bye` leave, as the end of the
//! input does. A command is taken on any line, a statement half written kept for
//! `\help`; an unknown one is a failure.
//!
//! A query prints its rows as a table, an `EXPLAIN` the plan's lines, a write the rows
//! it changed and a schema statement `ok`. A failure prints the error and, where it
//! names a part of the statement, the line it is on with a caret under it.
//!
//! A new system has the single shape (`LocalConfig::single()`); an existing one opens
//! in the shape its directory records. The partition, `sql` unless `--partition` names
//! another, is made if it is missing. Exits 1 on a failure, and 2 on a command line it
//! does not understand.

use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use db::magoi::{self, LocalConfig, Magoi, Shape, TreeCaps, shape_of};
use db::model::{self, tables};
use db::sql::{self, Params, ResultSet, Span};
use sqlparse::ast::Statement;
use tables::Value;

const USAGE: &str = "usage:\n  sql DIR [--partition NAME] [STATEMENT ...]\n\n\
                     Runs each STATEMENT on the system in DIR, made if DIR is missing or \
                     empty. With no\nSTATEMENT, a shell over standard input: each statement \
                     ended by a line that ends\nin `;`, and `\\help` lists its commands.";

/// What `\help` prints.
const HELP: &str = "\
A statement ends with `;` at the end of a line, and can span lines. Each runs in a
transaction of its own, committed when it succeeds.

  EXPLAIN <statement>   the plan of the statement, which is not run
  \\help, \\?             this help
  \\exit, \\bye           leave (also \\quit, \\q, and the end of input: Ctrl+Z then
                        Enter on Windows, Ctrl+D elsewhere)

Statements: CREATE TABLE, DROP TABLE, ALTER TABLE (ADD COLUMN, whose DEFAULT is what the
rows before it read, and DROP COLUMN), CREATE INDEX, DROP INDEX, SELECT (joins,
subqueries, UNION, GROUP BY, ORDER BY, LIMIT), INSERT, UPDATE, DELETE, EXPLAIN and
ANALYZE [table], which keeps statistics of a table (or of every table) for the planner.
The schema `system` lists what there is: SELECT * FROM system.tables;
(also system.columns, system.indexes, system.index_columns and system.statistics).";

/// The partition statements run on unless `--partition` names another.
const DEFAULT_PARTITION: &str = "sql";

/// A command of the shell: a line that starts with `\`.
#[derive(Debug, PartialEq)]
enum Command {
    Help,
    Exit,
}

impl Command {
    /// The command `line` is, if it starts with `\`: an unknown one is an error. A
    /// `;` after it is passed over.
    fn of(line: &str) -> Option<Result<Command, String>> {
        let word = line.trim().strip_prefix('\\')?;
        let word = word.strip_suffix(';').unwrap_or(word).trim_end();
        Some(match word {
            "help" | "?" => Ok(Command::Help),
            "exit" | "bye" | "quit" | "q" => Ok(Command::Exit),
            _ => Err(format!(
                "error: no command \\{word}: \\help lists the commands\n"
            )),
        })
    }
}

/// Whether the session goes on after a line or an argument.
enum Next {
    /// On, and whether what the line held succeeded.
    Go(bool),
    Exit,
}

struct Options {
    dir: PathBuf,
    partition: String,
    statements: Vec<String>,
}

fn parse(mut args: impl Iterator<Item = String>) -> Result<Options, String> {
    let (mut dir, mut partition, mut statements) = (None, None, Vec::new());
    while let Some(arg) = args.next() {
        if arg == "--partition" {
            let name = args.next().ok_or("--partition needs a name")?;
            if partition.replace(name).is_some() {
                return Err("--partition given twice".to_string());
            }
        } else if dir.is_none() {
            if arg.starts_with('-') {
                return Err(format!("unexpected option {arg}"));
            }
            dir = Some(PathBuf::from(arg));
        } else {
            statements.push(arg);
        }
    }
    Ok(Options {
        dir: dir.ok_or("no directory")?,
        partition: partition.unwrap_or_else(|| DEFAULT_PARTITION.to_string()),
        statements,
    })
}

/// A system opened, and the handle of the partition statements run on.
struct Session {
    db: tables::Db,
    _magoi: Magoi,
}

impl Session {
    fn open(dir: &Path, partition: &str) -> Result<Session, String> {
        let config = match shape_of(dir) {
            Ok(report) => config_of(report.shape),
            Err(magoi::Error::Io(e)) if e.kind() == io::ErrorKind::NotFound => {
                let empty = match std::fs::read_dir(dir) {
                    Ok(mut entries) => entries.next().is_none(),
                    Err(e) => e.kind() == io::ErrorKind::NotFound,
                };
                if !empty {
                    return Err(format!(
                        "{} holds files and no system: give a directory that is missing, \
                         empty or a system's",
                        dir.display()
                    ));
                }
                eprintln!(
                    "making a new system in {}, of one block server and one partition server",
                    dir.display()
                );
                config_of(LocalConfig::single().shape())
            }
            Err(e) => return Err(format!("reading the shape of {}: {e}", dir.display())),
        };
        let magoi = Magoi::local(dir, config).map_err(|e| format!("opening the system: {e}"))?;
        magoi
            .create_partition(partition, tables::KIND, TreeCaps::DEFAULT)
            .map_err(|e| format!("making the partition {partition}: {e}"))?;
        let handle = magoi
            .partition(partition)
            .map_err(|e| format!("opening the partition {partition}: {e}"))?;
        let db = tables::Db::new(&handle)
            .map_err(|e| format!("opening the partition {partition}: {e}"))?;
        Ok(Session { db, _magoi: magoi })
    }

    /// Runs one statement and prints what it gives, or why it failed: false if it
    /// failed.
    fn run(&self, text: &str) -> bool {
        match self.execute(text) {
            Ok(out) => {
                print!("{out}");
                true
            }
            Err(why) => {
                eprint!("{why}");
                false
            }
        }
    }

    fn execute(&self, text: &str) -> Result<String, String> {
        let prepared = sql::prepare(text).map_err(|e| failure(text, &e))?;
        let mut tx = self.db.begin().map_err(|e| format!("error: {e}\n"))?;
        let result =
            sql::execute(&mut tx, &prepared, &Params::new()).map_err(|e| failure(text, &e))?;
        tx.commit()
            .map_err(|e| format!("error: the commit failed: {e}\n"))?;
        Ok(render(text, &result))
    }

    /// Runs a command of the shell, if `line` is one.
    fn command(line: &str) -> Option<Next> {
        Some(match Command::of(line)? {
            Ok(Command::Help) => {
                println!("{HELP}");
                Next::Go(true)
            }
            Ok(Command::Exit) => Next::Exit,
            Err(why) => {
                eprint!("{why}");
                Next::Go(false)
            }
        })
    }

    /// Runs the statements and commands of the command line.
    fn run_arguments(&self, arguments: &[String]) -> ExitCode {
        for argument in arguments {
            let next = Self::command(argument).unwrap_or_else(|| Next::Go(self.run(argument)));
            match next {
                Next::Go(true) => {}
                Next::Go(false) => return ExitCode::FAILURE,
                Next::Exit => break,
            }
        }
        ExitCode::SUCCESS
    }

    /// Runs the statements and commands standard input gives: at a terminal, a shell.
    fn read_input(&self, dir: &Path, partition: &str) -> ExitCode {
        let interactive = io::stdin().is_terminal();
        if interactive {
            println!(
                "SQL on {}, partition {partition}. End a statement with `;`; \\help for help.",
                dir.display()
            );
        }
        let mut reader = Reader::default();
        prompt(interactive, &reader);
        for (number, line) in io::stdin().lock().lines().enumerate() {
            let mut line = match line {
                Ok(line) => line,
                Err(e) => {
                    eprintln!("error: reading standard input: {e}");
                    return ExitCode::FAILURE;
                }
            };
            // Windows PowerShell pipes a byte order mark ahead of the text.
            if number == 0 && line.starts_with('\u{feff}') {
                line.remove(0);
            }
            let next = match Self::command(&line) {
                Some(next) => next,
                None => Next::Go(reader.push(&line).is_none_or(|s| self.run(&s))),
            };
            match next {
                Next::Go(false) if !interactive => return ExitCode::FAILURE,
                Next::Go(_) => {}
                Next::Exit => return ExitCode::SUCCESS,
            }
            prompt(interactive, &reader);
        }
        if interactive {
            println!();
        }
        match reader.finish() {
            Some(statement) if !self.run(&statement) => ExitCode::FAILURE,
            _ => ExitCode::SUCCESS,
        }
    }
}

/// The config of a system of `shape`, with the models of this crate.
fn config_of(shape: Shape) -> LocalConfig {
    let base = if shape == LocalConfig::single().shape() {
        LocalConfig::single()
    } else {
        LocalConfig::default()
    };
    let mut config = LocalConfig {
        registry: model::registry(),
        block_servers: shape.block_servers,
        partition_servers: shape.partition_servers,
        ..base
    };
    config.lookup.replication = shape.replication;
    config.lookup.partition_replication = shape.partition_replication;
    config
}

fn prompt(interactive: bool, reader: &Reader) {
    if interactive {
        print!("{}", if reader.is_empty() { "sql> " } else { "...> " });
        let _ = io::stdout().flush();
    }
}

/// Gathers lines into statements: a statement ends with a line that ends in `;`.
#[derive(Default)]
struct Reader {
    text: String,
}

impl Reader {
    /// Takes a line, and gives the statement it ends, if it ends one. A blank line or a
    /// line of `--` before a statement is passed over.
    fn push(&mut self, line: &str) -> Option<String> {
        let trimmed = line.trim();
        if self.text.is_empty() && (trimmed.is_empty() || trimmed.starts_with("--")) {
            return None;
        }
        self.text.push_str(line);
        self.text.push('\n');
        trimmed
            .ends_with(';')
            .then(|| std::mem::take(&mut self.text))
    }

    fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// What is left at the end of the input, a statement with no `;`, if any.
    fn finish(self) -> Option<String> {
        (!self.text.trim().is_empty()).then_some(self.text)
    }
}

/// What a statement that succeeded prints.
fn render(text: &str, result: &ResultSet) -> String {
    let statement = sqlparse::parse(text).ok();
    if let Some(Statement::Explain { .. }) = statement {
        return result
            .rows()
            .iter()
            .flat_map(|row| row.iter().map(|value| format!("{}\n", cell(value))))
            .collect();
    }
    if !result.columns().is_empty() {
        return table(result);
    }
    match statement {
        Some(Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_)) => {
            format!(
                "{}\n",
                count(result.rows_changed(), "row changed", "rows changed")
            )
        }
        _ => "ok\n".to_string(),
    }
}

/// A query's result as a table.
fn table(result: &ResultSet) -> String {
    let header: Vec<String> = result.columns().iter().map(|c| escaped(c)).collect();
    let rows: Vec<Vec<String>> = result
        .rows()
        .iter()
        .map(|row| row.iter().map(cell).collect())
        .collect();
    laid_out(&header, &rows)
}

/// The columns' names, a rule, a line a row, each cell padded to its column's width,
/// and the count of rows.
fn laid_out(header: &[String], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = header.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let line = |cells: &[String]| {
        let padded: Vec<String> = cells
            .iter()
            .zip(&widths)
            .map(|(cell, &width)| format!("{cell:<width$}"))
            .collect();
        format!("{}\n", padded.join(" | ").trim_end())
    };
    let rule: Vec<String> = widths.iter().map(|&w| "-".repeat(w)).collect();
    let mut out = line(header);
    out.push_str(&rule.join("-+-"));
    out.push('\n');
    for row in rows {
        out.push_str(&line(row));
    }
    out.push_str(&format!("({})\n", count(rows.len() as u64, "row", "rows")));
    out
}

fn count(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// A value as a cell shows it: TEXT bare, a control character in it written `\u{..}`.
fn cell(value: &Value) -> String {
    match value {
        Value::Null => "NULL".to_string(),
        Value::Integer(n) => n.to_string(),
        Value::Real(r) => format!("{r:?}"),
        Value::Boolean(b) => if *b { "TRUE" } else { "FALSE" }.to_string(),
        Value::Text(s) => escaped(s),
        Value::Blob(bytes) => {
            let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
            format!("x'{hex}'")
        }
    }
}

fn escaped(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_control() {
                format!("\\u{{{:x}}}", u32::from(c))
            } else {
                c.to_string()
            }
        })
        .collect()
}

/// A failure's message: the error, and the line of the statement it names, with a
/// caret under the part.
fn failure(text: &str, err: &sql::Error) -> String {
    let mut out = format!("error: {err}\n");
    if let Some(span) = span_of(err) {
        out.push_str(&caret(text, span));
    }
    out
}

fn span_of(err: &sql::Error) -> Option<Span> {
    match err {
        sql::Error::Parse(e) => Some(e.span),
        sql::Error::Unsupported { span, .. } | sql::Error::Parameter { span, .. } => *span,
        sql::Error::Name { span, .. }
        | sql::Error::Invalid { span, .. }
        | sql::Error::Type { span, .. }
        | sql::Error::Evaluation { span, .. } => Some(*span),
        sql::Error::Db(_) | sql::Error::Stopped(_) => None,
    }
}

/// The line of `text` that `span` starts on, and under it a caret under the span's
/// part of that line, each indented two spaces.
fn caret(text: &str, span: Span) -> String {
    let boundary = |mut at: usize| {
        at = at.min(text.len());
        while !text.is_char_boundary(at) {
            at -= 1;
        }
        at
    };
    let start = boundary(span.start);
    let line_start = text[..start].rfind('\n').map_or(0, |i| i + 1);
    let line_end = text[start..].find('\n').map_or(text.len(), |i| start + i);
    let end = boundary(span.end).clamp(start, line_end);
    let line = text[line_start..line_end].trim_end_matches('\r');
    let shown: String = line
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let before = text[line_start..start].chars().count();
    let part = text[start..end].trim_end_matches('\r');
    let width = part.chars().count().max(1);
    format!(
        "  {}\n  {}{}\n",
        shown.trim_end(),
        " ".repeat(before),
        "^".repeat(width)
    )
}

fn main() -> ExitCode {
    let options = match parse(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(why) => {
            eprintln!("{why}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let session = match Session::open(&options.dir, &options.partition) {
        Ok(session) => session,
        Err(why) => {
            eprintln!("error: {why}");
            return ExitCode::FAILURE;
        }
    };
    if options.statements.is_empty() {
        session.read_input(&options.dir, &options.partition)
    } else {
        session.run_arguments(&options.statements)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statements_end_at_a_line_ending_in_a_semicolon() {
        let mut reader = Reader::default();
        assert_eq!(reader.push(""), None);
        assert_eq!(reader.push("-- a note"), None);
        assert!(reader.is_empty());
        assert_eq!(reader.push("SELECT a"), None);
        assert_eq!(
            reader.push("  FROM t; "),
            Some("SELECT a\n  FROM t; \n".to_string())
        );
        assert_eq!(reader.push("SELECT ';' -- not the end"), None);
        assert_eq!(
            reader.finish(),
            Some("SELECT ';' -- not the end\n".to_string())
        );
        assert_eq!(Reader::default().finish(), None);
    }

    #[test]
    fn a_line_starting_with_a_backslash_is_a_command() {
        assert_eq!(Command::of("\\help"), Some(Ok(Command::Help)));
        assert_eq!(Command::of("  \\?  "), Some(Ok(Command::Help)));
        for exit in ["\\exit", "\\bye", "\\quit", "\\q", "\\exit;", " \\bye ; "] {
            assert_eq!(Command::of(exit), Some(Ok(Command::Exit)), "{exit}");
        }
        assert!(matches!(Command::of("\\nope"), Some(Err(why)) if why.contains("\\nope")));
        assert_eq!(Command::of("SELECT 1;"), None);
        assert_eq!(Command::of("exit"), None);
    }

    /// Two spaces, `n` more, and `width` carets.
    fn marks(n: usize, width: usize) -> String {
        format!("  {}{}\n", " ".repeat(n), "^".repeat(width))
    }

    #[test]
    fn a_caret_marks_the_span_on_its_line() {
        let text = "SELECT a\n  FROM nowhere";
        let nowhere = text.find("nowhere").unwrap();
        assert_eq!(
            caret(text, Span::new(nowhere, text.len())),
            format!("    FROM nowhere\n{}", marks(7, 7))
        );
        // At the end, one caret after the text.
        assert_eq!(
            caret("SELECT", Span::new(6, 6)),
            format!("  SELECT\n{}", marks(6, 1))
        );
        // Characters are counted, not bytes.
        let text = "SELECT 'é', b";
        let b = text.find('b').unwrap();
        assert_eq!(
            caret(text, Span::new(b, b + 1)),
            format!("  {text}\n{}", marks(12, 1))
        );
    }

    #[test]
    fn a_table_aligns_its_cells() {
        let header = ["id".to_string(), "name".to_string()];
        let rows: Vec<Vec<String>> = [
            [Value::Integer(1), Value::text("ann")],
            [Value::Integer(20), Value::Null],
        ]
        .iter()
        .map(|row| row.iter().map(cell).collect())
        .collect();
        assert_eq!(
            laid_out(&header, &rows),
            "id | name\n---+-----\n1  | ann\n20 | NULL\n(2 rows)\n"
        );
        assert_eq!(laid_out(&header[..1], &[]), "id\n--\n(0 rows)\n");
        assert_eq!(cell(&Value::Real(1.0)), "1.0");
        assert_eq!(cell(&Value::Boolean(true)), "TRUE");
        assert_eq!(cell(&Value::text("a\nb")), "a\\u{a}b");
        assert_eq!(cell(&Value::Blob(vec![0x0a, 0xff])), "x'0aff'");
    }
}
