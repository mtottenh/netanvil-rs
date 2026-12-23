//! Lua patterns with bounded execution.
//!
//! Lua matches patterns in C, where nothing can interrupt it, and a short
//! pattern can backtrack for hours. The sandbox leaves cheap matches to Lua and
//! sends all others here. The language and the messages are the same.

use crate::backend::NUL_ENDS_PATTERN;

const MAX_CAPTURES: usize = 32;

/// Bounds the native stack: every quantifier and capture can add a frame.
const MAX_DEPTH: u32 = 200;

/// How often to look whether the time is up.
const STEPS_PER_CHECK: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Capture {
    /// Byte range of the subject.
    Text(usize, usize),
    /// An empty `()` capture.
    Position(usize),
    /// Still open. Never part of a result.
    Open(usize),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Match {
    pub start: usize,
    pub end: usize,
    pub captures: Vec<Capture>,
}

/// A malformed pattern, or `expired` returned true.
type Fallible<T> = Result<T, &'static str>;

/// Find the first match at or after byte `init`. With `anchor`, a leading `^`
/// ties the match to `init`; otherwise it is an ordinary character.
pub(crate) fn find(
    subject: &[u8],
    pattern: &[u8],
    init: usize,
    anchor: bool,
    expired: &dyn Fn() -> bool,
) -> Fallible<Option<Match>> {
    let end = pattern.iter().position(|c| *c == 0 && NUL_ENDS_PATTERN);
    let pattern = &pattern[..end.unwrap_or(pattern.len())];
    let anchored = anchor && pattern.first() == Some(&b'^');
    let mut matcher = Matcher {
        subject,
        pattern,
        captures: Vec::new(),
        depth: 0,
        steps: 0,
        expired,
    };
    for start in init..=subject.len() {
        matcher.captures.clear();
        if let Some(end) = matcher.matches(start, usize::from(anchored))? {
            let captures = std::mem::take(&mut matcher.captures);
            if captures.iter().any(|c| matches!(c, Capture::Open(_))) {
                return Err("unfinished capture");
            }
            return Ok(Some(Match {
                start,
                end,
                captures,
            }));
        }
        if anchored {
            break;
        }
    }
    Ok(None)
}

struct Matcher<'a> {
    subject: &'a [u8],
    pattern: &'a [u8],
    captures: Vec<Capture>,
    depth: u32,
    steps: usize,
    expired: &'a dyn Fn() -> bool,
}

impl Matcher<'_> {
    fn step(&mut self, cost: usize) -> Fallible<()> {
        self.steps += cost;
        if self.steps >= STEPS_PER_CHECK {
            self.steps = 0;
            if (self.expired)() {
                return Err("time limit exceeded");
            }
        }
        Ok(())
    }

    /// The end of the match of `pattern[p..]` at `s`.
    fn matches(&mut self, s: usize, p: usize) -> Fallible<Option<usize>> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err("pattern too complex");
        }
        let result = self.matches_here(s, p);
        self.depth -= 1;
        result
    }

    fn matches_here(&mut self, mut s: usize, mut p: usize) -> Fallible<Option<usize>> {
        loop {
            self.step(1)?;
            let Some(&c) = self.pattern.get(p) else {
                return Ok(Some(s));
            };
            let next = self.pattern.get(p + 1).copied();
            match (c, next) {
                (b'(', Some(b')')) => return self.open_capture(s, p + 2, Capture::Position(s)),
                (b'(', _) => return self.open_capture(s, p + 1, Capture::Open(s)),
                (b')', _) => return self.close_capture(s, p + 1),
                (b'%', Some(b'b')) => match self.balanced(s, p + 2)? {
                    Some(end) => {
                        s = end;
                        p += 4;
                        continue;
                    }
                    None => return Ok(None),
                },
                (b'%', Some(b'f')) => {
                    p += 2;
                    if self.pattern.get(p) != Some(&b'[') {
                        return Err("missing '[' after '%f' in pattern");
                    }
                    let end = self.item_end(p)?;
                    let before = s.checked_sub(1).map_or(0, |i| self.subject[i]);
                    let after = self.subject.get(s).copied().unwrap_or(0);
                    self.step(end - p)?;
                    if self.in_set(before, p, end - 1) || !self.in_set(after, p, end - 1) {
                        return Ok(None);
                    }
                    p = end;
                    continue;
                }
                (b'%', Some(digit)) if digit.is_ascii_digit() => {
                    match self.back_reference(s, digit)? {
                        Some(end) => {
                            s = end;
                            p += 2;
                            continue;
                        }
                        None => return Ok(None),
                    }
                }
                (b'$', None) => return Ok((s == self.subject.len()).then_some(s)),
                _ => {}
            }

            let end = self.item_end(p)?;
            match self.pattern.get(end) {
                Some(b'?') => {
                    if self.single(s, p, end)? {
                        if let Some(found) = self.matches(s + 1, end + 1)? {
                            return Ok(Some(found));
                        }
                    }
                    p = end + 1;
                }
                Some(b'*') => return self.longest(s, p, end, 0),
                Some(b'+') => return self.longest(s, p, end, 1),
                Some(b'-') => loop {
                    if let Some(found) = self.matches(s, end + 1)? {
                        return Ok(Some(found));
                    }
                    if !self.single(s, p, end)? {
                        return Ok(None);
                    }
                    s += 1;
                },
                _ => {
                    if !self.single(s, p, end)? {
                        return Ok(None);
                    }
                    s += 1;
                    p = end;
                }
            }
        }
    }

    /// As many repetitions of the item as possible, but at least `min`.
    fn longest(&mut self, s: usize, p: usize, end: usize, min: usize) -> Fallible<Option<usize>> {
        let mut count = 0;
        while self.single(s + count, p, end)? {
            count += 1;
        }
        loop {
            if count < min {
                return Ok(None);
            }
            if let Some(found) = self.matches(s + count, end + 1)? {
                return Ok(Some(found));
            }
            if count == 0 {
                return Ok(None);
            }
            count -= 1;
        }
    }

    fn open_capture(&mut self, s: usize, p: usize, capture: Capture) -> Fallible<Option<usize>> {
        if self.captures.len() >= MAX_CAPTURES {
            return Err("too many captures");
        }
        let level = self.captures.len();
        self.captures.push(capture);
        let found = self.matches(s, p)?;
        if found.is_none() {
            self.captures.truncate(level);
        }
        Ok(found)
    }

    fn close_capture(&mut self, s: usize, p: usize) -> Fallible<Option<usize>> {
        let last_open = self.captures.iter().enumerate().rev();
        let (index, start) = last_open
            .filter_map(|(i, c)| match c {
                Capture::Open(start) => Some((i, *start)),
                _ => None,
            })
            .next()
            .ok_or("invalid pattern capture")?;
        self.captures[index] = Capture::Text(start, s);
        let found = self.matches(s, p)?;
        if found.is_none() {
            self.captures[index] = Capture::Open(start);
        }
        Ok(found)
    }

    /// `%b` followed by the two delimiters at `p`.
    fn balanced(&mut self, s: usize, p: usize) -> Fallible<Option<usize>> {
        let &[open, close] = self.pattern.get(p..p + 2).ok_or("unbalanced pattern")? else {
            unreachable!("a slice of length two")
        };
        if self.subject.get(s) != Some(&open) {
            return Ok(None);
        }
        let mut nesting = 1;
        for i in s + 1..self.subject.len() {
            self.step(1)?;
            let c = self.subject[i];
            if c == close {
                nesting -= 1;
                if nesting == 0 {
                    return Ok(Some(i + 1));
                }
            } else if c == open {
                nesting += 1;
            }
        }
        Ok(None)
    }

    fn back_reference(&mut self, s: usize, digit: u8) -> Fallible<Option<usize>> {
        let index = usize::from(digit).checked_sub(usize::from(b'1'));
        let capture = index.and_then(|i| self.captures.get(i).copied());
        let text = match capture {
            Some(Capture::Text(start, end)) => start..end,
            Some(Capture::Position(_)) => return Ok(None),
            Some(Capture::Open(_)) | None => return Err("invalid capture index"),
        };
        self.step(text.len())?;
        let end = s + text.len();
        let same = self.subject.get(s..end) == Some(&self.subject[text]);
        Ok(same.then_some(end))
    }

    /// Where the single-character item at `p` ends.
    fn item_end(&mut self, p: usize) -> Fallible<usize> {
        match self.pattern[p] {
            b'%' if p + 1 < self.pattern.len() => Ok(p + 2),
            b'%' => Err("malformed pattern (ends with '%')"),
            b'[' => {
                let mut i = p + 1;
                if self.pattern.get(i) == Some(&b'^') {
                    i += 1;
                }
                // The first character is part of the set even if it is a ']'.
                loop {
                    self.step(1)?;
                    match self.pattern.get(i) {
                        None => return Err("malformed pattern (missing ']')"),
                        Some(b'%') => i += 2,
                        Some(_) => i += 1,
                    }
                    if self.pattern.get(i) == Some(&b']') {
                        return Ok(i + 1);
                    }
                }
            }
            _ => Ok(p + 1),
        }
    }

    /// Whether the item in `pattern[p..end]` matches the character at `s`.
    fn single(&mut self, s: usize, p: usize, end: usize) -> Fallible<bool> {
        self.step(end - p)?;
        let Some(&c) = self.subject.get(s) else {
            return Ok(false);
        };
        Ok(match self.pattern[p] {
            b'.' => true,
            b'%' => in_class(c, self.pattern[p + 1]),
            b'[' => self.in_set(c, p, end - 1),
            literal => literal == c,
        })
    }

    /// `p` is at the '[' and `last` at the ']' of the set.
    fn in_set(&self, c: u8, p: usize, last: usize) -> bool {
        let mut i = p + 1;
        let negated = self.pattern[i] == b'^';
        if negated {
            i += 1;
        }
        while i < last {
            let item = self.pattern[i];
            if item == b'%' {
                if in_class(c, self.pattern[i + 1]) {
                    return !negated;
                }
                i += 2;
            } else if self.pattern[i + 1] == b'-' && i + 2 < last {
                if (item..=self.pattern[i + 2]).contains(&c) {
                    return !negated;
                }
                i += 3;
            } else {
                if item == c {
                    return !negated;
                }
                i += 1;
            }
        }
        negated
    }
}

fn in_class(c: u8, class: u8) -> bool {
    let member = match class.to_ascii_lowercase() {
        b'a' => c.is_ascii_alphabetic(),
        b'c' => c.is_ascii_control(),
        b'd' => c.is_ascii_digit(),
        b'g' => c.is_ascii_graphic(),
        b'l' => c.is_ascii_lowercase(),
        b'p' => c.is_ascii_punctuation(),
        b's' => c == b' ' || (b'\t'..=b'\r').contains(&c),
        b'u' => c.is_ascii_uppercase(),
        b'w' => c.is_ascii_alphanumeric(),
        b'x' => c.is_ascii_hexdigit(),
        b'z' => c == 0,
        _ => return class == c,
    };
    member != class.is_ascii_uppercase()
}
