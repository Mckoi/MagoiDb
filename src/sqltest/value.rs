//! Values as a script writes them (`docs/sql-test-suite-plan.md`, section 4): read
//! from text and written as text, compared by their type and contents; rows of them,
//! and the comparison of two lists of rows.
//!
//! A value is written as the dialect writes a literal: `NULL`, `1`, `-1`, `1.0`,
//! `1e300`, `TRUE`, `FALSE`, `'it''s'`, `x'0aff'`, and for the REALs SQL cannot write,
//! `NaN`, `-NaN`, `inf` and `-inf`. The words are read without regard to ASCII case. A
//! TEXT value can run over lines, the line feed part of it.

use crate::model::tables::Value;

/// A row: a value for each column.
pub(super) type Row = Vec<Value>;

/// A place in a list of lines, for reading values that can run over them.
pub(super) struct Cursor<'a> {
    lines: &'a [&'a str],
    /// The line, an index into the list.
    pub(super) line: usize,
    /// The byte in the line.
    pos: usize,
}

impl<'a> Cursor<'a> {
    /// At the start of line `line` of `lines`.
    pub(super) fn new(lines: &'a [&'a str], line: usize) -> Self {
        Self {
            lines,
            line,
            pos: 0,
        }
    }

    fn rest(&self) -> &'a str {
        &self.lines[self.line][self.pos..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn bump(&mut self) {
        if let Some(c) = self.peek() {
            self.pos += c.len_utf8();
        }
    }

    pub(super) fn skip_spaces(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t')) {
            self.bump();
        }
    }

    /// Whether the cursor is at the end of its line, spaces aside.
    pub(super) fn at_end(&mut self) -> bool {
        self.skip_spaces();
        self.peek().is_none()
    }

    /// Takes `c` if it is next, spaces aside.
    pub(super) fn eat(&mut self, c: char) -> bool {
        self.skip_spaces();
        if self.peek() == Some(c) {
            self.bump();
            true
        } else {
            false
        }
    }

    /// Whether `c` is next, spaces aside; not taken.
    pub(super) fn peek_is(&mut self, c: char) -> bool {
        self.skip_spaces();
        self.peek() == Some(c)
    }

    /// The characters up to a comma, a space, an `=` or the end of the line, taken.
    fn word(&mut self) -> &'a str {
        let rest = self.rest();
        let len = rest.find([',', ' ', '\t', '=']).unwrap_or(rest.len());
        self.pos += len;
        &rest[..len]
    }

    /// The characters of a name: ASCII letters, digits and `_`, taken.
    pub(super) fn name_chars(&mut self) -> &'a str {
        let rest = self.rest();
        let len = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(rest.len());
        self.pos += len;
        &rest[..len]
    }

    /// Text in quotes `q`, the quote doubled inside, on this line alone; the cursor is
    /// at the opening quote.
    pub(super) fn quoted(&mut self, q: char) -> Result<String, String> {
        self.bump();
        let mut out = String::new();
        loop {
            match self.peek() {
                None => return Err(format!("{q} not closed on its line")),
                Some(c) if c == q => {
                    self.bump();
                    if self.peek() == Some(q) {
                        self.bump();
                        out.push(q);
                    } else {
                        return Ok(out);
                    }
                }
                Some(c) => {
                    self.bump();
                    out.push(c);
                }
            }
        }
    }

    /// A TEXT value, which can run over lines; the cursor is at the opening quote.
    fn text(&mut self) -> Result<String, String> {
        self.bump();
        let mut out = String::new();
        loop {
            match self.peek() {
                None => {
                    if self.line + 1 >= self.lines.len() {
                        return Err("a TEXT value not closed".to_string());
                    }
                    out.push('\n');
                    self.line += 1;
                    self.pos = 0;
                }
                Some('\'') => {
                    self.bump();
                    if self.peek() == Some('\'') {
                        self.bump();
                        out.push('\'');
                    } else {
                        return Ok(out);
                    }
                }
                Some(c) => {
                    self.bump();
                    out.push(c);
                }
            }
        }
    }

    /// The rest of the line, taken.
    pub(super) fn take_rest(&mut self) -> &'a str {
        let rest = self.rest();
        self.pos += rest.len();
        rest
    }
}

/// Reads one value at the cursor, spaces before it skipped.
pub(super) fn read_value(c: &mut Cursor) -> Result<Value, String> {
    c.skip_spaces();
    match c.peek() {
        None => Err("a value missing".to_string()),
        Some('\'') => c.text().map(Value::Text),
        Some('x' | 'X') if c.rest()[1..].starts_with('\'') => {
            c.bump();
            let hex = c.quoted('\'')?;
            read_blob(&hex)
        }
        Some(_) => read_word(c.word()),
    }
}

/// A BLOB from its hex digits.
fn read_blob(hex: &str) -> Result<Value, String> {
    if !hex.len().is_multiple_of(2) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("not a BLOB: x'{hex}'"));
    }
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("two hex digits"))
        .collect::<Vec<u8>>();
    Ok(Value::Blob(bytes))
}

/// A value that is a word: `NULL`, `TRUE`, `FALSE`, a number, `NaN` or `inf`.
fn read_word(word: &str) -> Result<Value, String> {
    let upper = word.to_ascii_uppercase();
    match upper.as_str() {
        "NULL" => return Ok(Value::Null),
        "TRUE" => return Ok(Value::Boolean(true)),
        "FALSE" => return Ok(Value::Boolean(false)),
        "NAN" => return Ok(Value::Real(f64::NAN)),
        "-NAN" => return Ok(Value::Real(-f64::NAN)),
        "INF" => return Ok(Value::Real(f64::INFINITY)),
        "-INF" => return Ok(Value::Real(f64::NEG_INFINITY)),
        _ => {}
    }
    let digits = word.strip_prefix('-').unwrap_or(word);
    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
        return word
            .parse::<i64>()
            .map(Value::Integer)
            .map_err(|_| format!("an INTEGER out of range: {word}"));
    }
    if is_real(digits) {
        let x = word
            .parse::<f64>()
            .map_err(|_| format!("not a value: {word}"))?;
        if x.is_infinite() {
            return Err(format!("a REAL out of range: {word} (write inf)"));
        }
        return Ok(Value::Real(x));
    }
    if word.is_empty() {
        return Err("a value missing".to_string());
    }
    Err(format!("not a value: {word}"))
}

/// Whether `s` is a REAL as the dialect writes one, without its sign: digits, a point
/// and digits, then an optional exponent; or digits and an exponent.
fn is_real(s: &str) -> bool {
    let (mantissa, exponent) = match s.find(['e', 'E']) {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    };
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    let mantissa_ok = match mantissa.split_once('.') {
        Some((whole, fraction)) => digits(whole) && digits(fraction),
        None => digits(mantissa) && exponent.is_some(),
    };
    let exponent_ok = match exponent {
        None => true,
        Some(e) => digits(e.strip_prefix(['+', '-']).unwrap_or(e)),
    };
    mantissa_ok && exponent_ok
}

/// Reads a row at the cursor: values separated by commas, to the end of the line the
/// last one ends on. The cursor is left on that line.
pub(super) fn read_row(c: &mut Cursor) -> Result<Row, String> {
    let mut row = vec![read_value(c)?];
    loop {
        if c.at_end() {
            return Ok(row);
        }
        if !c.eat(',') {
            return Err(format!(
                "expected `,` or the end of the line after a value, found `{}`",
                c.rest()
            ));
        }
        row.push(read_value(c)?);
    }
}

/// Reads one value from the whole of `text`, which may run over lines.
pub(super) fn parse_value(text: &str) -> Result<Value, String> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut c = Cursor::new(&lines, 0);
    let value = read_value(&mut c)?;
    if !c.at_end() || c.line + 1 != lines.len() {
        return Err(format!("more after a value: `{}`", c.rest()));
    }
    Ok(value)
}

/// Reads one row from the whole of `text`, which may run over lines.
pub(super) fn parse_row(text: &str) -> Result<Row, String> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut c = Cursor::new(&lines, 0);
    let row = read_row(&mut c)?;
    if c.line + 1 != lines.len() {
        return Err("more lines after a row".to_string());
    }
    Ok(row)
}

/// A value as a script writes it, the one text that reads back as it.
pub(super) fn write_value(value: &Value) -> String {
    match value {
        Value::Null => "NULL".to_string(),
        Value::Integer(n) => n.to_string(),
        Value::Real(x) => write_real(*x),
        Value::Boolean(true) => "TRUE".to_string(),
        Value::Boolean(false) => "FALSE".to_string(),
        Value::Text(text) => format!("'{}'", text.replace('\'', "''")),
        Value::Blob(bytes) => {
            let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
            format!("x'{hex}'")
        }
        Value::Stored(_) => unreachable!("a script uploads nothing and asks for no reference"),
    }
}

/// A REAL: the shortest text that reads back as the same bits, with a point or an
/// exponent (Rust's `{:?}`), or `NaN`, `-NaN`, `inf`, `-inf`.
fn write_real(x: f64) -> String {
    if x.is_nan() {
        if x.is_sign_negative() { "-NaN" } else { "NaN" }.to_string()
    } else if x.is_infinite() {
        if x < 0.0 { "-inf" } else { "inf" }.to_string()
    } else {
        format!("{x:?}")
    }
}

/// A row as a script writes it: its values separated by `, `.
pub(super) fn write_row(row: &[Value]) -> String {
    row.iter().map(write_value).collect::<Vec<_>>().join(", ")
}

/// Whether two values are the same: of one type with the same contents, a REAL by its
/// bits, but a NaN matches any NaN of its sign (the text carries no payload).
pub(super) fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Real(x), Value::Real(y)) if x.is_nan() && y.is_nan() => {
            x.is_sign_negative() == y.is_sign_negative()
        }
        _ => a == b,
    }
}

/// Whether two rows are the same, value by value.
pub(super) fn same_row(a: &[Value], b: &[Value]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| same(x, y))
}

/// `rows` sorted by their text.
pub(super) fn sorted(rows: &[Row]) -> Vec<Row> {
    let mut keyed: Vec<(String, Row)> = rows.iter().map(|r| (write_row(r), r.clone())).collect();
    keyed.sort_by(|a, b| a.0.cmp(&b.0));
    keyed.into_iter().map(|(_, r)| r).collect()
}

/// How the rows given differ from the rows expected.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Mismatch {
    /// Rows in any order: the rows expected and not given, and the rows given and not
    /// expected, each as many times as it is over, sorted by text.
    Rows {
        missing: Vec<Row>,
        unexpected: Vec<Row>,
    },
    /// Rows in order: all of each.
    Order { expected: Vec<Row>, got: Vec<Row> },
}

/// Compares the rows `got` with the rows `expected`: in order if `ordered`, else as
/// two collections in which a row counts as many times as it is there.
pub(super) fn compare_rows(expected: &[Row], got: &[Row], ordered: bool) -> Option<Mismatch> {
    if ordered {
        let same =
            expected.len() == got.len() && expected.iter().zip(got).all(|(e, g)| same_row(e, g));
        return (!same).then(|| Mismatch::Order {
            expected: expected.to_vec(),
            got: got.to_vec(),
        });
    }
    let expected = sorted(expected);
    let got = sorted(got);
    let mut used = vec![false; expected.len()];
    let mut unexpected = Vec::new();
    for row in &got {
        let found = (0..expected.len()).find(|&i| !used[i] && same_row(&expected[i], row));
        match found {
            Some(i) => used[i] = true,
            None => unexpected.push(row.clone()),
        }
    }
    let missing: Vec<Row> = expected
        .into_iter()
        .zip(used)
        .filter(|(_, used)| !used)
        .map(|(row, _)| row)
        .collect();
    (!missing.is_empty() || !unexpected.is_empty()).then_some(Mismatch::Rows {
        missing,
        unexpected,
    })
}
