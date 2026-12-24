//! Text that comes from somebody else.

use std::borrow::Cow;

/// Whether a character controls a terminal, begins a new line, or changes the
/// direction and with it the order in which others are shown.
fn is_control(c: char) -> bool {
    let changes_direction = matches!(
        c,
        '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    );
    c.is_control() || changes_direction || matches!(c, '\u{2028}' | '\u{2029}')
}

/// The text without characters that make it look like something else, for people
/// to read. They are shown the way Rust writes them.
///
/// Names and messages of other nodes, and what targets have sent, have to go
/// through this before they get into a report or a log.
pub fn printable(text: &str) -> Cow<'_, str> {
    if !text.contains(is_control) {
        return text.into();
    }
    let mut shown = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        match is_control(c) {
            true => shown.extend(c.escape_default()),
            false => shown.push(c),
        }
    }
    shown.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_control_characters_are_changed() {
        let plain = "Büro 3: \"C:\\x\" ─ 100 µs";
        assert!(matches!(printable(plain), Cow::Borrowed(text) if text == plain));
        assert_eq!(
            printable("a\x1b[2J\r\nb\u{9b}1m\x7f"),
            "a\\u{1b}[2J\\r\\nb\\u{9b}1m\\u{7f}"
        );
        assert_eq!(
            printable("a\u{202e}b\u{2028}c\u{2069}\u{200f}"),
            "a\\u{202e}b\\u{2028}c\\u{2069}\\u{200f}"
        );
        assert_eq!(printable(&printable("\n")), "\\n");
    }
}
