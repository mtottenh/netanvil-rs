//! From a screen to what the terminal has to be told.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;

/// Knows what the terminal shows, and tells it only what is different.
#[derive(Default)]
pub struct Painter {
    shown: Buffer,
    /// What the terminal shows is not known.
    is_new: bool,
}

const PLAIN: &[u8] = b"\x1b[0m";
const CLEAR: &[u8] = b"\x1b[0m\x1b[2J";

impl Painter {
    /// Draw everything the next time.
    pub fn forget(&mut self) {
        self.is_new = true;
    }

    pub fn paint(&mut self, next: Buffer, out: &mut Vec<u8>) {
        if self.shown.area != next.area {
            self.is_new = true;
        }
        if std::mem::take(&mut self.is_new) {
            out.extend(CLEAR);
            self.shown = Buffer::empty(next.area);
        }
        // Where the cursor is, and which style is set.
        let (mut at, mut style) = (None, Style::reset());
        for (x, y) in different(&self.shown, &next) {
            let cell = &next[(x, y)];
            let symbol = match cell.symbol() {
                // Nothing that comes here should have any.
                symbol if symbol.contains(char::is_control) => "?",
                symbol => symbol,
            };
            if at != Some((x, y)) {
                go_to(x, y, out);
            }
            if cell.style() != style {
                style = cell.style();
                set(style, out);
            }
            if is_certain(symbol) {
                out.extend(symbol.as_bytes());
                at = Some((x + 1, y));
            } else {
                // Terminals do not agree on how wide it is. Nothing may be left of
                // what was there, and the next one has to be in its place.
                out.extend(std::iter::repeat_n(b' ', width(symbol).into()));
                go_to(x, y, out);
                out.extend(symbol.as_bytes());
                at = None;
            }
            // Behind the last column, terminals differ, too.
            at = at.filter(|(x, _)| *x < next.area.width);
        }
        if style != Style::reset() {
            out.extend(PLAIN);
        }
        self.shown = next;
    }
}

/// Where something else has to be written. This is not that of ratatui, because that
/// one leaves it to the terminal to erase the second half of a wide sign.
fn different<'a>(shown: &'a Buffer, next: &'a Buffer) -> impl Iterator<Item = (u16, u16)> + 'a {
    let Rect { width: end, .. } = next.area;
    (0..next.area.height).flat_map(move |y| {
        // How many of the next columns a wide sign further left covers.
        let (mut covered_before, mut covered) = (0, 0);
        (0..end).filter_map(move |x| {
            let (before, now) = (&shown[(x, y)], &next[(x, y)]);
            let is_different = covered == 0 && (covered_before > 0 || before != now);
            for (covered, cell) in [(&mut covered_before, before), (&mut covered, now)] {
                *covered = match *covered {
                    0 => width(cell.symbol()) - 1,
                    more => more - 1,
                };
            }
            is_different.then_some((x, y))
        })
    })
}

fn width(symbol: &str) -> u16 {
    match is_certain(symbol) {
        true => 1,
        false => Span::raw(symbol).width().max(1) as u16,
    }
}

/// Takes one column everywhere: ASCII, and the signs that the view uses.
fn is_certain(symbol: &str) -> bool {
    let mut chars = symbol.chars();
    let (Some(c), None) = (chars.next(), chars.next()) else {
        return false;
    };
    c.is_ascii() || matches!(c, '\u{2500}'..='\u{25ff}' | '←'..='↓' | '·' | '…' | '–' | '×' | '›')
}

fn go_to(x: u16, y: u16, out: &mut Vec<u8>) {
    out.extend(format!("\x1b[{};{}H", y + 1, x + 1).as_bytes());
}

fn set(style: Style, out: &mut Vec<u8>) {
    out.extend(b"\x1b[0");
    let modifiers = [
        (Modifier::BOLD, 1),
        (Modifier::DIM, 2),
        (Modifier::ITALIC, 3),
        (Modifier::UNDERLINED, 4),
        (Modifier::REVERSED, 7),
    ];
    for (modifier, code) in modifiers {
        if style.add_modifier.contains(modifier) {
            out.extend(format!(";{code}").as_bytes());
        }
    }
    for (colour, begin) in [(style.fg, 30), (style.bg, 40)] {
        if let Some(code) = colour.and_then(code) {
            out.extend(format!(";{}", begin + code).as_bytes());
        }
    }
    out.push(b'm');
}

/// The colours that people choose for their terminal. The view uses no others.
fn code(colour: Color) -> Option<u8> {
    Some(match colour {
        Color::Black => 0,
        Color::Red => 1,
        Color::Green => 2,
        Color::Yellow => 3,
        Color::Blue => 4,
        Color::Magenta => 5,
        Color::Cyan => 6,
        Color::Gray => 7,
        _ => return None,
    })
}

/// What was drawn, limited to a size that is no mistake.
pub fn area(width: u16, height: u16) -> Rect {
    match (width, height) {
        // Some do not know their size.
        (0, _) | (_, 0) => Rect::new(0, 0, 80, 24),
        (width, height) => Rect::new(0, 0, width.min(1_000), height.min(500)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Screen;

    /// Numbers that look random, and are the same each time.
    struct Dice(u64);

    impl Dice {
        fn below(&mut self, end: usize) -> usize {
            self.0 = self.0.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(1);
            (self.0 >> 33) as usize % end
        }
    }

    const TEXTS: [&str; 8] = [
        "Rate/s 1,234",
        "█▄▁░▒╌┤─━",
        "▶ LATE ›",
        "名前",
        "e\u{301}é",
        "👩‍💻🦀",
        "   ",
        "ﬀ—“”",
    ];

    fn draw_something(screen: &mut Buffer, dice: &mut Dice) {
        let area = screen.area;
        for _ in 0..dice.below(12) {
            let (x, y) = (
                dice.below(area.width.into()),
                dice.below(area.height.into()),
            );
            let style = match dice.below(4) {
                0 => Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
                1 => Style::new().add_modifier(Modifier::DIM),
                _ => Style::new(),
            };
            screen.set_string(x as u16, y as u16, TEXTS[dice.below(TEXTS.len())], style);
        }
    }

    fn shown(screen: &Buffer) -> String {
        let rows = screen.content().chunks(screen.area.width.into());
        let rows = rows.map(|row| {
            let mut text = String::new();
            let mut hidden = 0;
            for cell in row {
                if hidden == 0 {
                    text.push_str(cell.symbol());
                    hidden = Span::raw(cell.symbol()).width();
                }
                hidden -= 1;
            }
            text.trim_end().to_owned()
        });
        rows.collect::<Vec<_>>().join("\n").trim_end().into()
    }

    #[test]
    fn the_terminal_shows_what_was_drawn_after_every_change() {
        let mut dice = Dice(7);
        let (mut painter, mut out) = (Painter::default(), Vec::new());
        let mut terminal = Screen::new(80, 24);
        let mut screen = Buffer::empty(Rect::new(0, 0, 30, 6));
        for round in 0..500 {
            match dice.below(20) {
                0 => {
                    let (width, height) = (1 + dice.below(40), 1 + dice.below(8));
                    screen = Buffer::empty(Rect::new(0, 0, width as u16, height as u16));
                }
                1 => screen.reset(),
                2 => painter.forget(),
                _ => {}
            }
            draw_something(&mut screen, &mut dice);
            out.clear();
            painter.paint(screen.clone(), &mut out);
            terminal.feed(&out);
            assert_eq!(terminal.text(), shown(&screen), "round {round}");
            assert!(terminal.unknown.is_empty(), "{:?}", terminal.unknown);
            // Nothing is sent twice.
            out.clear();
            painter.paint(screen.clone(), &mut out);
            assert_eq!(out, b"", "round {round}");
        }
    }

    /// Terminals and programs do not agree on the width of every sign. What comes
    /// after it stays in its place.
    #[test]
    fn a_sign_with_another_width_does_not_move_the_others() {
        let mut terminal = Screen::new(20, 2);
        terminal.is_narrow = true;
        let mut screen = Buffer::empty(Rect::new(0, 0, 20, 2));
        screen.set_string(0, 0, "a名b🦀c|", Style::new());
        screen.set_string(0, 1, "123456789|", Style::new());
        let (mut painter, mut out) = (Painter::default(), Vec::new());
        painter.paint(screen.clone(), &mut out);
        terminal.feed(&out);
        assert_eq!(terminal.text(), "a名 b🦀 c|\n123456789|");
        // Nothing is left of a wide sign.
        screen.reset();
        screen.set_string(0, 0, "xyz", Style::new());
        out.clear();
        painter.paint(screen, &mut out);
        terminal.feed(&out);
        assert_eq!(terminal.text(), "xyz");
    }

    #[test]
    fn styles_end_with_what_has_them() {
        let mut screen = Buffer::empty(Rect::new(0, 0, 6, 1));
        let loud = Style::new()
            .fg(Color::Yellow)
            .add_modifier(Modifier::REVERSED);
        screen.set_string(0, 0, "ab", loud);
        screen.set_string(2, 0, "c", Style::new());
        screen.set_string(3, 0, "d", Style::new().add_modifier(Modifier::BOLD));
        let mut out = Vec::new();
        let mut painter = Painter::default();
        painter.paint(screen, &mut out);
        let sent = String::from_utf8(out).unwrap();
        let expected = "\x1b[0m\x1b[2J\x1b[1;1H\x1b[0;7;33mab\x1b[0mc\x1b[0;1md\x1b[0m";
        assert_eq!(sent, expected);
    }
}
