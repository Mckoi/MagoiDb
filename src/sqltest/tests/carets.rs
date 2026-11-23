//! Carets (section 5): spans drawn and read back, at the start and the end of a line,
//! over two lines, under letters outside ASCII, the empty span at the end, and the
//! spans carets cannot draw.

use crate::sql::Span;
use crate::sqltest::report::{draw_carets, read_carets};

/// Draws `span` on `text`, asserts the caret lines, and reads them back to it.
#[track_caller]
fn round_trip(text: &str, span: Span, expected: &[(usize, &str)]) {
    let drawn = draw_carets(text, span).expect("drawn");
    let lines: Vec<(usize, &str)> = drawn.iter().map(|(k, c)| (*k, c.as_str())).collect();
    assert_eq!(lines, expected);
    assert_eq!(read_carets(text, &lines), Ok(span));
}

#[test]
fn on_one_line() {
    let text = "SELECT a FROM t";
    round_trip(text, Span::new(0, 6), &[(0, "^^^^^^")]);
    round_trip(text, Span::new(7, 8), &[(0, "       ^")]);
    round_trip(text, Span::new(14, 15), &[(0, "              ^")]);
    round_trip(text, Span::new(0, 15), &[(0, "^^^^^^^^^^^^^^^")]);
}

/// The empty span at the end of the text is a caret under the script's `;`, which
/// stands after the text's last character.
#[test]
fn the_empty_span_at_the_end() {
    round_trip("DROP TABLE", Span::new(10, 10), &[(0, "          ^")]);
    round_trip("SELECT\n  a FROM ", Span::new(16, 16), &[(1, "         ^")]);
}

/// A span over two lines: from its start to the end of the first line, and from the
/// start of the last; and over three, all of the line between.
#[test]
fn over_lines() {
    let text = "  SELECT a,\n    b\n  FROM t";
    round_trip(text, Span::new(9, 17), &[(0, "         ^^"), (1, "^^^^^")]);
    round_trip(
        text,
        Span::new(9, 22),
        &[(0, "         ^^"), (1, "^^^^^"), (2, "^^^^")],
    );
}

/// A caret under each character, whatever its bytes: a span counts bytes.
#[test]
fn under_letters_outside_ascii() {
    let text = "DROP TABLE café_表";
    let start = text.find("café").unwrap();
    round_trip(
        text,
        Span::new(start, text.len()),
        &[(0, "           ^^^^^^")],
    );
    let after = text.find('_').unwrap();
    round_trip(
        text,
        Span::new(after, text.len()),
        &[(0, "               ^^")],
    );
}

#[test]
fn what_carets_cannot_draw() {
    let text = "SELECT a,\n\nb";
    // An empty span not at the end.
    assert_eq!(draw_carets(text, Span::new(3, 3)), None);
    // A span over a line of which it holds no character: the empty line.
    assert_eq!(draw_carets(text, Span::new(7, 12)), None);
    // A span that starts at a line feed, or ends just after one.
    assert_eq!(draw_carets(text, Span::new(9, 12)), None);
    assert_eq!(draw_carets(text, Span::new(7, 10)), None);
    // A span not on characters' boundaries, or past the text.
    assert_eq!(draw_carets("é", Span::new(1, 2)), None);
    assert_eq!(draw_carets(text, Span::new(0, 99)), None);
}

/// Carets one to the left, one to the right, one too short and one too long are each
/// a span of their own, which the reader gives and the run then compares.
#[test]
fn carets_moved_read_as_other_spans() {
    let text = "DROP TABLE nope";
    let read = |c: &str| read_carets(text, &[(0, c)]);
    assert_eq!(read("           ^^^^"), Ok(Span::new(11, 15)));
    assert_eq!(read("          ^^^^"), Ok(Span::new(10, 14)));
    assert_eq!(read("            ^^^"), Ok(Span::new(12, 15)));
    assert_eq!(read("           ^^^"), Ok(Span::new(11, 14)));
    assert!(read("           ^^^^^").is_err());
}
