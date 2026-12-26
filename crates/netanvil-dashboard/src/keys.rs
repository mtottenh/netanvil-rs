//! From the bytes of a terminal to keys.

use std::time::{Duration, Instant};

use crate::app::Key;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    Key(Key),
    /// Text that was not typed. It must not act as keys.
    Paste(String),
}

/// What was read, as far as its end is not known yet.
#[derive(Default)]
pub struct Parser {
    rest: Vec<u8>,
    paste: Option<Vec<u8>>,
    last: Option<Instant>,
}

/// The Esc key sends the byte with which the codes of other keys begin. Those come at
/// once, so if nothing follows for this long, it was the key.
const ESC_ALONE: Duration = Duration::from_millis(100);
/// If the end of a pasted text gets lost, what is typed after this is typed.
const PASTE_ENDS: Duration = Duration::from_secs(1);
/// More than any field can take.
const MAX_PASTE: usize = 64 * 1024;
/// No key has a longer code.
const MAX_CODE: usize = 32;

const END_OF_PASTE: &[u8] = b"\x1b[201~";

/// What some bytes begin with, and how many of them belong to it.
#[derive(Debug, PartialEq)]
enum Next {
    Key(Key, usize),
    BeginOfPaste(usize),
    Nothing(usize),
    Incomplete,
}

impl Parser {
    pub fn feed(&mut self, bytes: &[u8], now: Instant) -> Vec<Input> {
        self.last = Some(now);
        let mut found = Vec::new();
        match &mut self.paste {
            Some(paste) => paste.extend(bytes),
            None => self.rest.extend(bytes),
        }
        loop {
            if self.paste.is_some() {
                if !self.end_of_paste(&mut found) {
                    break;
                }
                continue;
            }
            match next(&self.rest) {
                Next::Key(key, length) => {
                    found.push(Input::Key(key));
                    self.rest.drain(..length);
                }
                Next::Nothing(length) => {
                    self.rest.drain(..length);
                }
                Next::BeginOfPaste(length) => {
                    self.rest.drain(..length);
                    self.paste = Some(std::mem::take(&mut self.rest));
                }
                Next::Incomplete => break,
            }
        }
        found
    }

    /// Returns whether it was there.
    fn end_of_paste(&mut self, found: &mut Vec<Input>) -> bool {
        let Some(paste) = &mut self.paste else {
            return false;
        };
        let mut windows = paste.windows(END_OF_PASTE.len());
        let Some(at) = windows.position(|w| w == END_OF_PASTE) else {
            let surplus = paste.len().saturating_sub(MAX_PASTE);
            paste.drain(..surplus);
            return false;
        };
        self.rest = paste.split_off(at + END_OF_PASTE.len());
        paste.truncate(at);
        let text = String::from_utf8_lossy(paste).into_owned();
        self.paste = None;
        found.push(Input::Paste(text));
        true
    }

    /// When to call [`Self::settle`] if nothing else comes.
    pub fn settles_at(&self) -> Option<Instant> {
        let patience = match (&self.paste, &self.rest[..]) {
            (Some(_), _) => PASTE_ENDS,
            (None, []) => return None,
            (None, _) => ESC_ALONE,
        };
        Some(self.last? + patience)
    }

    /// Nothing else has come, so what is there is all.
    pub fn settle(&mut self, now: Instant) -> Vec<Input> {
        if self.settles_at().is_none_or(|at| now < at) {
            return Vec::new();
        }
        if let Some(paste) = self.paste.take() {
            let text = String::from_utf8_lossy(&paste).into_owned();
            return vec![Input::Paste(text)];
        }
        // The key that begins the code, and then the others.
        let rest = std::mem::take(&mut self.rest);
        let mut found = match rest[0] {
            0x1b => vec![Input::Key(Key::Esc)],
            _ => Vec::new(),
        };
        found.extend(self.feed(&rest[1..], now));
        found
    }
}

fn next(bytes: &[u8]) -> Next {
    let control = |byte: u8| char::from(byte | 0x60);
    match *bytes {
        [] => Next::Incomplete,
        [0x1b, ..] => code(bytes),
        [b'\r' | b'\n', ..] => Next::Key(Key::Enter, 1),
        [b'\t', ..] => Next::Key(Key::Tab, 1),
        [0x7f | 0x08, ..] => Next::Key(Key::Backspace, 1),
        [byte @ 0x01..=0x1a, ..] => Next::Key(Key::Ctrl(control(byte)), 1),
        [0x1c, ..] => Next::Key(Key::Ctrl('\\'), 1),
        [0x00..=0x1f, ..] => Next::Nothing(1),
        _ => character(bytes),
    }
}

fn character(bytes: &[u8]) -> Next {
    let length = match bytes[0] {
        0x00..=0x7f => 1,
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => return Next::Nothing(1),
    };
    let there = &bytes[..length.min(bytes.len())];
    match std::str::from_utf8(there) {
        Ok(text) => match text.chars().next() {
            Some(c) if !c.is_control() => Next::Key(Key::Char(c), length),
            _ => Next::Nothing(length),
        },
        // Its end is missing.
        Err(e) if e.error_len().is_none() => Next::Incomplete,
        Err(_) => Next::Nothing(1),
    }
}

/// What begins with an escape character.
fn code(bytes: &[u8]) -> Next {
    let named = |last: u8| match last {
        b'A' => Some(Key::Up),
        b'B' => Some(Key::Down),
        b'C' => Some(Key::Right),
        b'D' => Some(Key::Left),
        b'H' => Some(Key::Home),
        b'F' => Some(Key::End),
        b'M' => Some(Key::Enter),
        b'Z' => Some(Key::BackTab),
        _ => None,
    };
    let found = |key: Option<Key>, length| match key {
        Some(key) => Next::Key(key, length),
        None => Next::Nothing(length),
    };
    match *bytes {
        [_] => Next::Incomplete,
        [_, b'O'] | [_, b'['] => Next::Incomplete,
        [_, b'O', last, ..] => found(named(last), 3),
        // Function keys of the Linux console.
        [_, b'[', b'['] => Next::Incomplete,
        [_, b'[', b'[', _, ..] => Next::Nothing(4),
        [_, b'[', ..] => {
            let is_last = |byte: &u8| (0x40..=0x7e).contains(byte);
            let Some(end) = bytes[2..].iter().take(MAX_CODE).position(is_last) else {
                return match bytes.len() < MAX_CODE + 2 {
                    true => Next::Incomplete,
                    false => Next::Nothing(MAX_CODE + 2),
                };
            };
            let (length, last) = (end + 3, bytes[end + 2]);
            // Whether Shift or Ctrl are held makes no difference here.
            let numbers = bytes[2..end + 2].split(|byte| *byte == b';');
            let number = numbers.map(<[u8]>::to_vec).next().unwrap_or_default();
            match (&number[..], last) {
                (b"200", b'~') => Next::BeginOfPaste(length),
                (b"1" | b"7", b'~') => Next::Key(Key::Home, length),
                (b"4" | b"8", b'~') => Next::Key(Key::End, length),
                (b"5", b'~') => Next::Key(Key::PageUp, length),
                (b"6", b'~') => Next::Key(Key::PageDown, length),
                (_, b'~' | b'M') => Next::Nothing(length),
                _ => found(named(last), length),
            }
        }
        // Escape, and then another key.
        _ => Next::Key(Key::Esc, 1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(bytes: &[u8]) -> Vec<Input> {
        let now = Instant::now();
        let mut parser = Parser::default();
        let mut found = parser.feed(bytes, now);
        found.extend(parser.settle(now + ESC_ALONE));
        assert_eq!(parser.settles_at(), None, "{bytes:?}");
        // The same if every byte comes alone.
        let mut parser = Parser::default();
        let each = bytes.iter();
        let mut one_by_one: Vec<_> = each.flat_map(|b| parser.feed(&[*b], now)).collect();
        one_by_one.extend(parser.settle(now + ESC_ALONE));
        assert_eq!(found, one_by_one, "{bytes:?}");
        found
    }

    fn all(keys: &[Key]) -> Vec<Input> {
        keys.iter().copied().map(Input::Key).collect()
    }

    #[test]
    fn keys_have_one_code_or_several() {
        for (bytes, expected) in [
            (
                &b"a?\xc3\xa4\xe2\x82\xac"[..],
                &[
                    Key::Char('a'),
                    Key::Char('?'),
                    Key::Char('ä'),
                    Key::Char('€'),
                ][..],
            ),
            (
                b"\r\n\t\x7f\x08",
                &[
                    Key::Enter,
                    Key::Enter,
                    Key::Tab,
                    Key::Backspace,
                    Key::Backspace,
                ],
            ),
            (
                b"\x03\x0c\x1a\x1c",
                &[
                    Key::Ctrl('c'),
                    Key::Ctrl('l'),
                    Key::Ctrl('z'),
                    Key::Ctrl('\\'),
                ],
            ),
            (b"\x1b[A\x1bOA\x1b[1;5A", &[Key::Up, Key::Up, Key::Up]),
            (
                b"\x1b[B\x1b[C\x1b[D\x1b[Z",
                &[Key::Down, Key::Right, Key::Left, Key::BackTab],
            ),
            (b"\x1b[H\x1b[1~\x1bOH\x1b[7~", &[Key::Home; 4]),
            (b"\x1b[F\x1b[4~\x1bOF\x1b[8~", &[Key::End; 4]),
            (b"\x1b[5~\x1b[6~", &[Key::PageUp, Key::PageDown]),
        ] {
            assert_eq!(keys(bytes), all(expected), "{bytes:?}");
        }
    }

    #[test]
    fn escape_is_known_when_nothing_follows() {
        assert_eq!(keys(b"\x1b"), all(&[Key::Esc]));
        assert_eq!(keys(b"\x1b\x1b"), all(&[Key::Esc, Key::Esc]));
        // Typed one after the other, but they came together.
        assert_eq!(keys(b"\x1bl"), all(&[Key::Esc, Key::Char('l')]));
        assert_eq!(keys(b"\x1b\x1b[A"), all(&[Key::Esc, Key::Up]));
        // The key for the agent before looks like the beginning of a code.
        assert_eq!(keys(b"\x1b["), all(&[Key::Esc, Key::Char('[')]));
        let mut parser = Parser::default();
        let now = Instant::now();
        assert_eq!(parser.feed(b"\x1b", now), []);
        assert_eq!(parser.settle(now + ESC_ALONE / 2), []);
        assert_eq!(parser.feed(b"[A", now + ESC_ALONE), all(&[Key::Up]));
    }

    #[test]
    fn what_no_key_sends_does_nothing() {
        let odd = [
            // Unknown keys, answers of the terminal, the mouse.
            &b"\x1b[3~\x1b[15~\x1b[[A\x1bOP\x1b[?1;2c\x1b[<0;1;2M\x1b[0;276;0c"[..],
            // Not UTF-8, and an end of a paste that never began.
            b"\xff\xc0\x80\xe2\x82\x00\xc2\x9b\x1b[201~",
        ];
        for bytes in odd {
            assert_eq!(keys(bytes), [], "{bytes:?}");
        }
        // Far too long.
        let mut long = b"\x1b[".to_vec();
        long.extend([b'1'; MAX_CODE]);
        long.push(b'x');
        assert_eq!(keys(&long), all(&[Key::Char('x')]));
    }

    #[test]
    fn pasted_text_is_no_keys() {
        let paste = |text: &str| Input::Paste(text.into());
        let found = keys(b"a\x1b[200~s\ny\x1b[201~b");
        let key = |c| Input::Key(Key::Char(c));
        assert_eq!(found, [key('a'), paste("s\ny"), key('b')]);
        // Its end is lost. Keys work again after a while.
        let now = Instant::now();
        let mut parser = Parser::default();
        assert_eq!(parser.feed(b"\x1b[200~abc", now), []);
        assert_eq!(parser.settle(now + ESC_ALONE), []);
        assert_eq!(parser.settle(now + PASTE_ENDS), [paste("abc")]);
        assert_eq!(parser.feed(b"q", now), [key('q')]);
        // Nobody can fill the memory with it.
        parser.feed(b"\x1b[200~", now);
        (0..100).for_each(|_| assert_eq!(parser.feed(&[b'x'; 4096], now), []));
        let found = parser.feed(END_OF_PASTE, now);
        assert!(matches!(&found[..], [Input::Paste(text)] if text.len() <= MAX_PASTE));
    }
}
