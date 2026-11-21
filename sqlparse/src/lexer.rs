//! Turns source text into tokens. Private: tokens are not part of the public API.

use crate::ast::Parameter;
use crate::{ParseError, Span};

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Token {
    pub(crate) kind: TokenKind,
    pub(crate) span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TokenKind {
    Integer(i64),
    /// The digits `9223372036854775808`, one more than the largest `i64`.
    /// They are in range only as the operand of a unary minus, which the
    /// parser checks.
    IntegerMinMagnitude,
    Decimal(f64),
    Parameter(Parameter),
    String(String),
    Ident(String),
    Keyword(Keyword),
    Star,
    Comma,
    Dot,
    Semicolon,
    LParen,
    RParen,
    Plus,
    Minus,
    Slash,
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    /// Always the last token, so the parser never runs off the end.
    Eof,
}

/// Declares the reserved words. The `Keyword` enum, `Keyword::ALL` and
/// `Keyword::as_str` all come from the one list below, so a keyword cannot be
/// in one of them and missing from another.
macro_rules! keywords {
    ($($variant:ident => $text:literal,)*) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(crate) enum Keyword {
            $($variant,)*
        }

        impl Keyword {
            #[cfg(test)]
            const ALL: &'static [Keyword] = &[$(Keyword::$variant,)*];

            pub(crate) fn as_str(self) -> &'static str {
                match self {
                    $(Keyword::$variant => $text,)*
                }
            }

            /// The keyword `word` spells, ignoring case.
            fn from_word(word: &str) -> Option<Self> {
                let mut buffer = [0; MAX_KEYWORD_LEN];
                let upper = buffer.get_mut(..word.len())?;
                upper.copy_from_slice(word.as_bytes());
                upper.make_ascii_uppercase();
                match &*upper {
                    $(text if text == $text.as_bytes() => Some(Keyword::$variant),)*
                    _ => None,
                }
            }
        }

        const MAX_KEYWORD_LEN: usize = {
            let mut max = 0;
            $(if $text.len() > max { max = $text.len(); })*
            max
        };
    };
}

keywords! {
    Select => "SELECT",
    From => "FROM",
    Where => "WHERE",
    And => "AND",
    Or => "OR",
    Not => "NOT",
    As => "AS",
    Join => "JOIN",
    Inner => "INNER",
    Left => "LEFT",
    Right => "RIGHT",
    Full => "FULL",
    Outer => "OUTER",
    On => "ON",
    Group => "GROUP",
    Order => "ORDER",
    By => "BY",
    Asc => "ASC",
    Desc => "DESC",
    Exists => "EXISTS",
    In => "IN",
    Cross => "CROSS",
    Distinct => "DISTINCT",
    Null => "NULL",
    True => "TRUE",
    False => "FALSE",
    Cast => "CAST",
    Is => "IS",
    Having => "HAVING",
    Like => "LIKE",
    Regexp => "REGEXP",
    Escape => "ESCAPE",
    Between => "BETWEEN",
    Collate => "COLLATE",
    Limit => "LIMIT",
    Union => "UNION",
    All => "ALL",
    Isnull => "ISNULL",
    Notnull => "NOTNULL",
}

/// The most tokens `tokenize` reserves room for before it has seen them.
/// Without a cap, input that is mostly a comment or a string would reserve
/// many times its own size.
const MAX_RESERVED_TOKENS: usize = 1024;

pub(crate) fn tokenize(src: &str) -> Result<Vec<Token>, ParseError> {
    let bytes = src.as_bytes();
    // Typical SQL has a token per four or five bytes, so a typical statement
    // needs one allocation here rather than a series of reallocations.
    let mut tokens = Vec::with_capacity((src.len() / 3 + 2).min(MAX_RESERVED_TOKENS));
    let mut pos = 0;

    while let Some(&byte) = bytes.get(pos) {
        let start = pos;
        if is_ascii_whitespace(byte) {
            pos += 1;
            continue;
        }
        if matches!(byte, b'-' | b'/')
            && let Some(end) = comment_end(&src[start..])
        {
            pos = start + end;
            continue;
        }
        let kind = match byte {
            b'0'..=b'9' => lex_number(src, &mut pos)?,
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => lex_word(src, &mut pos),
            b'\'' => lex_string(src, &mut pos)?,
            b'?' => lex_numbered_parameter(src, &mut pos)?,
            b':' | b'@' | b'$' => lex_named_parameter(src, &mut pos, char::from(byte))?,
            _ => {
                let ch = src[start..].chars().next().unwrap_or_default();
                if !byte.is_ascii() && ch.is_whitespace() {
                    pos += ch.len_utf8();
                    continue;
                }
                lex_symbol(bytes, &mut pos, ch)?
            }
        };
        tokens.push(Token {
            kind,
            span: Span::new(start, pos),
        });
    }

    let end = Span::new(src.len(), src.len());
    tokens.push(Token {
        kind: TokenKind::Eof,
        span: end,
    });
    Ok(tokens)
}

/// The ASCII characters that `char::is_whitespace` accepts. Unlike
/// `u8::is_ascii_whitespace`, this includes the vertical tab.
fn is_ascii_whitespace(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\x0B' | b'\x0C' | b'\r')
}

/// The length of the comment that `rest` starts with, if it starts with one.
/// Comments are as in SQLite: `--` runs to the end of the line, and `/*` runs
/// to the next `*/`, or to the end of the input if there is none. Block
/// comments do not nest.
fn comment_end(rest: &str) -> Option<usize> {
    if rest.starts_with("--") {
        Some(rest.find('\n').unwrap_or(rest.len()))
    } else if let Some(body) = rest.strip_prefix("/*") {
        let close = body.find("*/");
        Some(close.map_or(rest.len(), |index| index + 4))
    } else {
        None
    }
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Moves `pos` past a run of word characters and returns the text from
/// `start` to there.
fn take_word<'a>(src: &'a str, pos: &mut usize, start: usize) -> &'a str {
    let bytes = src.as_bytes();
    while bytes.get(*pos).copied().is_some_and(is_word_byte) {
        *pos += 1;
    }
    &src[start..*pos]
}

/// Lexes an integer (`42`) or a decimal (`4.25`). A decimal needs digits on
/// both sides of the point and has no exponent.
fn lex_number(src: &str, pos: &mut usize) -> Result<TokenKind, ParseError> {
    let start = *pos;
    // Take the whole word so that `12abc` is one bad literal, not `12` then `abc`.
    let mut text = take_word(src, pos, start);

    // A `.` is part of the number only when a digit follows it. Otherwise it
    // is left as its own token, so `1.x` and `1.` lex as before.
    let rest = &src.as_bytes()[*pos..];
    let has_fraction = rest.first() == Some(&b'.') && rest.get(1).is_some_and(u8::is_ascii_digit);
    if has_fraction {
        *pos += 1; // `.`
        text = take_word(src, pos, start);
    }

    let all_digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
    let fail = |kind: &str, problem: &str| {
        let span = Span::new(start, start + text.len());
        ParseError::new(format!("{kind} literal `{text}` {problem}"), span)
    };

    let Some((whole, fraction)) = text.split_once('.') else {
        if !all_digits(text) {
            return Err(fail("integer", "is not a valid number"));
        }
        return match text.parse::<u64>() {
            Ok(value) if value <= i64::MAX as u64 => Ok(TokenKind::Integer(value as i64)),
            Ok(value) if value == i64::MIN.unsigned_abs() => Ok(TokenKind::IntegerMinMagnitude),
            _ => Err(fail("integer", "is out of range")),
        };
    };
    // Rust's float parser also accepts exponents, `inf` and `nan`, so the
    // shape is checked here before it sees the text.
    if !all_digits(whole) || !all_digits(fraction) {
        return Err(fail("decimal", "is not a valid number"));
    }
    match text.parse::<f64>() {
        Ok(value) if value.is_finite() => Ok(TokenKind::Decimal(value)),
        _ => Err(fail("decimal", "is out of range")),
    }
}

fn lex_word(src: &str, pos: &mut usize) -> TokenKind {
    let text = take_word(src, pos, *pos);
    match Keyword::from_word(text) {
        Some(keyword) => TokenKind::Keyword(keyword),
        None => TokenKind::Ident(text.to_string()),
    }
}

/// Lexes a single-quoted string. A doubled quote (`''`) stands for one quote.
fn lex_string(src: &str, pos: &mut usize) -> Result<TokenKind, ParseError> {
    let start = *pos;
    *pos += 1; // opening quote
    let mut value = String::new();
    while let Some(length) = src[*pos..].find('\'') {
        value.push_str(&src[*pos..*pos + length]);
        *pos += length + 1;
        if src.as_bytes().get(*pos) != Some(&b'\'') {
            return Ok(TokenKind::String(value));
        }
        value.push('\'');
        *pos += 1;
    }
    Err(ParseError::new(
        "unterminated string literal",
        Span::new(start, src.len()),
    ))
}

/// The largest parameter number, as in SQLite's default build.
const MAX_PARAMETER_NUMBER: u32 = 32766;

/// Lexes `?` or `?NNN`. As in SQLite, only the digits belong to the
/// parameter, so `?1abc` is `?1` followed by the name `abc`.
fn lex_numbered_parameter(src: &str, pos: &mut usize) -> Result<TokenKind, ParseError> {
    let start = *pos;
    *pos += 1; // `?`
    let bytes = src.as_bytes();
    while bytes.get(*pos).is_some_and(u8::is_ascii_digit) {
        *pos += 1;
    }
    let digits = &src[start + 1..*pos];
    if digits.is_empty() {
        return Ok(TokenKind::Parameter(Parameter::Positional));
    }
    match digits.parse() {
        Ok(number) if (1..=MAX_PARAMETER_NUMBER).contains(&number) => {
            Ok(TokenKind::Parameter(Parameter::Numbered(number)))
        }
        _ => Err(ParseError::new(
            format!("parameter number must be between ?1 and ?{MAX_PARAMETER_NUMBER}"),
            Span::new(start, *pos),
        )),
    }
}

/// Lexes `:name`, `@name` or `$name`. The name is any run of letters, digits
/// and underscores, and may start with a digit.
fn lex_named_parameter(src: &str, pos: &mut usize, prefix: char) -> Result<TokenKind, ParseError> {
    let start = *pos;
    *pos += 1; // the prefix
    let name = take_word(src, pos, start + 1);
    if name.is_empty() {
        return Err(ParseError::new(
            format!("expected a parameter name after `{prefix}`"),
            Span::new(start, start + 1),
        ));
    }
    let name = name.to_string();
    Ok(TokenKind::Parameter(Parameter::Named { prefix, name }))
}

/// Lexes an operator or punctuation character `ch`, which starts at `pos`.
fn lex_symbol(bytes: &[u8], pos: &mut usize, ch: char) -> Result<TokenKind, ParseError> {
    let start = *pos;
    *pos += 1;
    let mut followed_by = |expected| {
        let found = bytes.get(*pos) == Some(&expected);
        if found {
            *pos += 1;
        }
        found
    };
    // Two-character operators are tried before their one-character prefixes.
    let kind = match ch {
        '*' => TokenKind::Star,
        ',' => TokenKind::Comma,
        '.' => TokenKind::Dot,
        ';' => TokenKind::Semicolon,
        '(' => TokenKind::LParen,
        ')' => TokenKind::RParen,
        '+' => TokenKind::Plus,
        '-' => TokenKind::Minus,
        '/' => TokenKind::Slash,
        '=' => TokenKind::Eq,
        '<' if followed_by(b'=') => TokenKind::LtEq,
        '<' if followed_by(b'>') => TokenKind::NotEq,
        '<' => TokenKind::Lt,
        '>' if followed_by(b'=') => TokenKind::GtEq,
        '>' => TokenKind::Gt,
        '!' if followed_by(b'=') => TokenKind::NotEq,
        _ => {
            let span = Span::new(start, start + ch.len_utf8());
            return Err(ParseError::new(
                format!("unexpected character `{ch}`"),
                span,
            ));
        }
    };
    Ok(kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(src: &str) -> Vec<TokenKind> {
        let tokens = tokenize(src).unwrap();
        tokens.into_iter().map(|token| token.kind).collect()
    }

    #[test]
    fn two_character_operators() {
        assert_eq!(
            kinds("< <= <> != > >= ="),
            [
                TokenKind::Lt,
                TokenKind::LtEq,
                TokenKind::NotEq,
                TokenKind::NotEq,
                TokenKind::Gt,
                TokenKind::GtEq,
                TokenKind::Eq,
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn keywords_are_case_insensitive_and_identifiers_keep_their_case() {
        assert_eq!(
            kinds("select Select FROM Users"),
            [
                TokenKind::Keyword(Keyword::Select),
                TokenKind::Keyword(Keyword::Select),
                TokenKind::Keyword(Keyword::From),
                TokenKind::Ident("Users".to_string()),
                TokenKind::Eof,
            ]
        );
    }

    /// `Keyword::ALL` comes from the same list as the enum, so no keyword
    /// can be missing from it. This checks the words themselves.
    #[test]
    fn every_keyword_is_recognised() {
        for &keyword in Keyword::ALL {
            let text = keyword.as_str();
            assert_eq!(text, text.to_uppercase());
            let lower = text.to_lowercase();
            assert_eq!(kinds(text), [TokenKind::Keyword(keyword), TokenKind::Eof]);
            assert_eq!(kinds(&lower), [TokenKind::Keyword(keyword), TokenKind::Eof]);
        }
        let mut names: Vec<_> = Keyword::ALL
            .iter()
            .map(|keyword| keyword.as_str())
            .collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), Keyword::ALL.len());
    }

    #[test]
    fn comments_are_skipped() {
        let a = || TokenKind::Ident("a".to_string());
        let b = || TokenKind::Ident("b".to_string());
        let cases = [
            ("a -- to the end of the line\nb", vec![a(), b()]),
            ("a--b", vec![a()]),
            ("a -- no newline", vec![a()]),
            // Only a line feed ends the comment.
            ("a -- one\r still the comment\nb", vec![a(), b()]),
            ("a /* block */ b", vec![a(), b()]),
            ("a/**/b", vec![a(), b()]),
            ("a /* two\nlines */ b", vec![a(), b()]),
            // The `/` that opens a comment cannot also close it.
            ("a /*/ b */ b", vec![a(), b()]),
            // Block comments do not nest.
            ("a /* /* */ b", vec![a(), b()]),
            ("a /* -- */ b", vec![a(), b()]),
            ("a -- /*\nb", vec![a(), b()]),
            // An unterminated block comment runs to the end of the input.
            ("a /* b", vec![a()]),
            ("a /*", vec![a()]),
            ("a /* é */ b -- é", vec![a(), b()]),
            // One of each character is still an operator.
            ("a - -b", vec![a(), TokenKind::Minus, TokenKind::Minus, b()]),
            ("a / *", vec![a(), TokenKind::Slash, TokenKind::Star]),
            // Inside a string they are text.
            (
                "'--' '/*'",
                vec![
                    TokenKind::String("--".to_string()),
                    TokenKind::String("/*".to_string()),
                ],
            ),
        ];
        for (src, mut expected) in cases {
            expected.push(TokenKind::Eof);
            assert_eq!(kinds(src), expected, "for `{src}`");
        }
    }

    #[test]
    fn the_largest_integers() {
        assert_eq!(
            kinds("9223372036854775807 9223372036854775808 09223372036854775808"),
            [
                TokenKind::Integer(i64::MAX),
                TokenKind::IntegerMinMagnitude,
                TokenKind::IntegerMinMagnitude,
                TokenKind::Eof,
            ]
        );
        assert!(tokenize("9223372036854775809").is_err());
        assert!(tokenize("99999999999999999999999999").is_err());
    }

    #[test]
    fn a_dot_joins_a_number_only_before_a_digit() {
        let ident = |name: &str| TokenKind::Ident(name.to_string());
        assert_eq!(
            kinds("1.5 12.0625 t.a 1.x 1. 1.5.2"),
            [
                TokenKind::Decimal(1.5),
                TokenKind::Decimal(12.0625),
                ident("t"),
                TokenKind::Dot,
                ident("a"),
                TokenKind::Integer(1),
                TokenKind::Dot,
                ident("x"),
                TokenKind::Integer(1),
                TokenKind::Dot,
                TokenKind::Decimal(1.5),
                TokenKind::Dot,
                TokenKind::Integer(2),
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn parameters() {
        let named = |prefix: char, name: &str| {
            let name = name.to_string();
            TokenKind::Parameter(Parameter::Named { prefix, name })
        };
        assert_eq!(
            kinds("? ?1 ?007 ?32766 :a @b_2 $C :1x ?1abc"),
            [
                TokenKind::Parameter(Parameter::Positional),
                TokenKind::Parameter(Parameter::Numbered(1)),
                TokenKind::Parameter(Parameter::Numbered(7)),
                TokenKind::Parameter(Parameter::Numbered(32766)),
                named(':', "a"),
                named('@', "b_2"),
                named('$', "C"),
                named(':', "1x"),
                // Only the digits belong to a numbered parameter.
                TokenKind::Parameter(Parameter::Numbered(1)),
                TokenKind::Ident("abc".to_string()),
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn token_spans_are_byte_ranges() {
        let tokens = tokenize("a >= 'é' b").unwrap();
        let spans: Vec<_> = tokens.iter().map(|token| token.span).collect();
        assert_eq!(
            spans,
            [
                Span::new(0, 1),
                Span::new(2, 4),
                Span::new(5, 9),
                Span::new(10, 11),
                Span::new(11, 11),
            ]
        );
    }
}
