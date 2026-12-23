//! Text that comes from somebody else.

use std::borrow::Cow;

/// The text without characters that control a terminal or begin a new line, for
/// people to read. They are shown the way Rust writes them.
///
/// Names and messages of other nodes, and what targets have sent, have to go
/// through this before they get into a report or a log.
pub fn printable(text: &str) -> Cow<'_, str> {
    if !text.contains(char::is_control) {
        return text.into();
    }
    let mut shown = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        match c.is_control() {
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
        assert_eq!(printable(&printable("\n")), "\\n");
    }
}
