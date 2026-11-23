//! Rewriting a file with what its steps gave (`docs/sql-test-suite-plan.md`, section
//! 8). Each blessed statement is written again in place: its lines as they were, the
//! old caret lines left out and the new ones put in, and its new expectation after it,
//! indented as its first line is. Nothing else in the file is touched: every other
//! line keeps its bytes and its ending, and a new line takes the file's ending.

use super::format::{self, Script, Statement, Step};
use super::report;
use super::run::Blessing;

/// `source`, the text of `script`, with each blessing written in; refused unless the
/// text it gives reads back as a script whose every statement is the same, with the
/// expectation it had or the one its blessing gives, as a script writes it. So a
/// blessing never writes a file that does not read, or that reads as something else.
pub(super) fn bless(
    source: &str,
    script: &Script,
    blessings: &[Blessing],
) -> Result<String, String> {
    let text = apply(source, blessings);
    let read =
        format::parse(&text).map_err(|err| format!("the blessed file would not read: {err}"))?;
    let (before, after) = (statements(script), statements(&read));
    if before.len() != after.len() {
        return Err("the blessed file would hold another number of statements".to_string());
    }
    for (old, new) in before.iter().zip(&after) {
        let expect = blessings
            .iter()
            .find(|b| b.statement.place.start == old.place.start)
            .map_or(&old.expect, |b| &b.expect);
        let same = old.text == new.text
            && report::write_expect(&old.text, expect)
                == report::write_expect(&new.text, &new.expect);
        if !same {
            return Err(format!(
                "the statement at line {} would read back with another expectation",
                new.line
            ));
        }
    }
    Ok(text)
}

/// Every statement of a script, setups and tests, in the order of the file.
fn statements(script: &Script) -> Vec<&Statement> {
    let steps = script
        .setups
        .iter()
        .flat_map(|s| &s.steps)
        .chain(script.tests.iter().flat_map(|t| &t.steps));
    let mut statements: Vec<&Statement> = steps
        .filter_map(|step| match step {
            Step::Statement(s) => Some(s),
            _ => None,
        })
        .collect();
    statements.sort_by_key(|s| s.place.start);
    statements
}

/// `source` with each blessing written in.
pub(super) fn apply(source: &str, blessings: &[Blessing]) -> String {
    let lines = format::split_lines(source);
    let ending = lines
        .iter()
        .map(|(_, e)| *e)
        .find(|e| !e.is_empty())
        .unwrap_or("\n");
    // Each line as its text and its ending, so that a new line can hold line feeds.
    let mut out: Vec<(String, &str)> = lines.iter().map(|(c, e)| (c.to_string(), *e)).collect();
    let mut blessings: Vec<&Blessing> = blessings.iter().collect();
    blessings.sort_by_key(|b| std::cmp::Reverse(b.statement.place.start));
    for blessing in blessings {
        let place = &blessing.statement.place;
        let (carets, after) = report::write_expect(&blessing.statement.text, &blessing.expect);
        // The statement's lines keep their own endings; the new lines take the file's.
        // A statement is inside a block, so the lines replaced end before the last.
        let mut new: Vec<(String, &str)> = Vec::new();
        for (k, &index) in place.text_lines.iter().enumerate() {
            new.push((lines[index].0.to_string(), lines[index].1));
            new.extend(
                carets
                    .iter()
                    .filter(|(ck, _)| *ck == k)
                    .map(|(_, c)| (c.clone(), ending)),
            );
        }
        new.extend(
            after
                .iter()
                .map(|l| (format!("{}{l}", place.indent), ending)),
        );
        out.splice(place.start..place.end, new);
    }
    let mut text = String::with_capacity(source.len());
    for (line, e) in out {
        // A TEXT value's line feeds take the file's ending too.
        text.push_str(&line.replace('\n', ending));
        text.push_str(e);
    }
    text
}
