//! Pieces that several screens are made of.

use netanvil_proto::watch::{Node, Thread, Time};
use ratatui::buffer::Buffer;
use ratatui::layout::{Alignment, Constraint, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Cell, HighlightSpacing, Row, Scrollbar, ScrollbarOrientation, ScrollbarState, StatefulWidget,
    Table, TableState, Widget,
};

use super::{Look, Page};
use crate::app::Item;
use crate::findings::{word_of_thread, Word};
use crate::fmt;
use crate::model::workers;

/// One line of an area. It has no height if it is not in it.
pub fn row(area: Rect, y: u16) -> Rect {
    Rect {
        y: area.y + y.min(area.height),
        height: u16::from(y < area.height),
        ..area
    }
}

/// Cut `area` below its first `height` rows.
pub fn split(area: Rect, height: u16) -> (Rect, Rect) {
    let height = height.min(area.height);
    let rest = Rect {
        y: area.y + height,
        height: area.height - height,
        ..area
    };
    (Rect { height, ..area }, rest)
}

/// Side by side, with a gap of two columns.
pub fn beside(area: Rect, width: u16) -> (Rect, Rect) {
    let width = width.min(area.width);
    let x = (area.x + width + 2).min(area.right());
    let second = Rect {
        x,
        width: area.right() - x,
        ..area
    };
    (Rect { width, ..area }, second)
}

/// Without the first `x` columns.
pub fn from(area: Rect, x: u16) -> Rect {
    let x = x.min(area.width);
    Rect {
        x: area.x + x,
        width: area.width - x,
        ..area
    }
}

pub fn width_of(text: &str) -> usize {
    Span::raw(text).width()
}

/// The beginning of a text that takes at most `width` columns.
fn beginning(text: &str, width: usize) -> &str {
    let mut used = 0;
    let end = text.char_indices().find(|(at, c)| {
        used += width_of(&text[*at..at + c.len_utf8()]);
        used > width
    });
    &text[..end.map_or(text.len(), |(at, _)| at)]
}

/// As many columns as are given, for a table. Too long texts end with `…`.
pub fn pad(text: &str, width: usize) -> String {
    let used = width_of(text);
    match used <= width {
        true => format!("{text}{}", " ".repeat(width - used)),
        false => {
            let cut = beginning(text, width.saturating_sub(1));
            let rest = width - width_of(cut).min(width);
            format!("{cut}…{}", " ".repeat(rest.saturating_sub(1)))
        }
    }
}

/// A line that says with `…` that it goes on.
pub fn clip(line: Line<'static>, width: u16) -> Line<'static> {
    let width = usize::from(width);
    if line.width() <= width {
        return line;
    }
    let mut left = width.saturating_sub(1);
    let mut spans = Vec::new();
    for span in line.spans {
        let length = span.width();
        if length <= left {
            left -= length;
            spans.push(span);
            continue;
        }
        let cut = beginning(&span.content, left).trim_end();
        spans.push(Span::styled(format!("{cut}…"), span.style));
        break;
    }
    Line::from(spans)
}

/// Break text into lines of at most `width` columns.
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(4);
    let mut lines = vec![String::new()];
    for mut word in text.split_whitespace() {
        while !word.is_empty() {
            let line = lines.last_mut().expect("there is always one");
            let used = width_of(line);
            let length = width_of(word);
            if used == 0 {
                let cut = beginning(word, width);
                line.push_str(cut);
                word = &word[cut.len()..];
                if !word.is_empty() {
                    lines.push(String::new());
                }
            } else if used + 1 + length <= width {
                line.push(' ');
                line.push_str(word);
                word = "";
            } else {
                lines.push(String::new());
            }
        }
    }
    lines
}

/// A line across with a title in it, and something at its end.
pub fn heading(
    look: Look,
    area: Rect,
    buf: &mut Buffer,
    title: &str,
    more: Vec<Span<'static>>,
    right: &str,
) {
    if area.height == 0 {
        return;
    }
    for x in area.left()..area.right() {
        buf[(x, area.y)].set_char('─').set_style(look.dim());
    }
    let title = Span::styled(title.to_string(), look.bold());
    let mut line = vec![Span::raw(" "), title];
    line.extend(more);
    line.push(Span::raw(" "));
    let start = from(area, 1);
    let line = clip(Line::from(line), start.width);
    let used = line.width() as u16;
    // The text does not inherit the look of the line below it.
    (start.x..start.x + used).for_each(|x| buf[(x, area.y)].reset());
    line.render(start, buf);
    // The first part of it, if there is no room for all.
    let short = right.split(", ").next().unwrap_or_default();
    let fits = |text: &&str| used as usize + width_of(text) + 6 <= usize::from(area.width);
    let right = [right, short].into_iter().find(fits).unwrap_or_default();
    if !right.is_empty() {
        let width = width_of(right) as u16 + 2;
        let end = from(area, area.width - width - 1);
        Span::styled(format!(" {right} "), look.dim()).render(end, buf);
    }
}

/// Bars that lie, one below the other. They leave a gap between the rows.
pub const LYING: &str = "▆";

/// Mark the chosen row. Badges stay as they are, and so do bars and small charts:
/// turned around they would show the opposite.
pub fn mark(area: Rect, buf: &mut Buffer) {
    for x in area.left()..area.right() {
        let cell = &mut buf[(x, area.y)];
        let is_bar = matches!(
            cell.symbol(),
            "▁" | "▂" | "▃" | "▄" | "▅" | "▆" | "▇" | "█" | "░" | "▒"
        );
        let is_badge = cell.bg != Color::Reset || cell.modifier.contains(Modifier::REVERSED);
        if !is_bar && !is_badge {
            cell.set_style(
                Style::new()
                    .fg(Color::Reset)
                    .add_modifier(Modifier::REVERSED),
            );
        }
    }
}

pub struct Column {
    pub title: &'static str,
    /// 0 = all that is left.
    pub width: u16,
    pub right: bool,
    /// The highest number goes first when there is not enough room. 0 stays.
    pub leaves: u8,
}

pub const fn left(title: &'static str, width: u16, leaves: u8) -> Column {
    Column {
        title,
        width,
        right: false,
        leaves,
    }
}

pub const fn right(title: &'static str, width: u16, leaves: u8) -> Column {
    Column {
        title,
        width,
        right: true,
        leaves,
    }
}

/// Which columns there is room for, and how wide all of them are. One that takes the
/// rest needs at least 14.
pub fn fitting(columns: &[Column], width: u16) -> (Vec<usize>, Vec<u16>) {
    let need = |i: usize| match columns[i].width {
        0 => 15,
        width => width + 1,
    };
    // The sign in front of the chosen row.
    const MARK: u16 = 2;
    let mut shown: Vec<usize> = (0..columns.len()).collect();
    while shown.iter().map(|&i| need(i)).sum::<u16>() + MARK > width + 1 {
        let first = shown.iter().copied().max_by_key(|&i| columns[i].leaves);
        match first.filter(|&i| columns[i].leaves > 0) {
            Some(first) => shown.retain(|&i| i != first),
            None => break,
        }
    }
    let fixed = shown.iter().map(|&i| columns[i].width + 1);
    let rest = (width + 1).saturating_sub(fixed.sum::<u16>() + MARK);
    let widths = columns
        .iter()
        .map(|c| if c.width == 0 { rest } else { c.width });
    (shown, widths.collect())
}

impl Page<'_> {
    /// Rows that can be chosen, below a line with the titles of the columns. `cells`
    /// makes those of one item, for all columns, from their widths.
    pub fn table(
        &self,
        area: Rect,
        buf: &mut Buffer,
        columns: &[Column],
        items: &[Item],
        cells: impl Fn(&Item, &[u16]) -> Vec<Line<'static>>,
    ) {
        let look = self.look;
        if area.height == 0 || area.width < 10 {
            return;
        }
        let (shown, widths) = fitting(columns, area.width);
        let align = |column: &Column, line: Line<'static>| match column.right {
            true => Cell::from(line.alignment(Alignment::Right)),
            false => Cell::from(line),
        };
        // The titles stand in the heading of the list.
        let header = Row::new(shown.iter().map(|&i| {
            let title = match columns[i].title {
                "" => String::new(),
                title if width_of(title) < widths[i].into() => format!(" {title}"),
                title => title.into(),
            };
            align(&columns[i], Line::from(Span::styled(title, look.dim())))
        }));
        let constraints = shown.iter().map(|&i| Constraint::Length(widths[i]));
        let body = split(area, 1).1;
        let height = usize::from(body.height);
        self.rows.set(self.rows.get().max(height));
        let chosen = self.app.current();
        let at = chosen.and_then(|chosen| items.iter().position(|item| *item == chosen));
        // Keep the chosen row in sight, with the start of the list if possible.
        let offset = match at {
            Some(at) if at >= height => (at + 1 - height).min(items.len() - height),
            _ => 0,
        };
        let rows = items.iter().skip(offset).take(height).map(|item| {
            let mut all = cells(item, &widths);
            all.resize(columns.len(), Line::default());
            Row::new(shown.iter().map(|&i| {
                let line = clip(std::mem::take(&mut all[i]), widths[i]);
                align(&columns[i], line)
            }))
        });
        let table = Table::new(rows, constraints)
            .header(header)
            .column_spacing(1)
            .highlight_symbol("▶ ")
            .highlight_spacing(HighlightSpacing::Always);
        let at = at.map(|at| at - offset);
        let mut state = TableState::new().with_selected(at);
        StatefulWidget::render(table, area, buf, &mut state);
        if let Some(at) = at {
            mark(row(body, at as u16), buf);
        }
        self.scrollbar(body, buf, items.len(), offset);
    }

    pub fn scrollbar(&self, area: Rect, buf: &mut Buffer, length: usize, offset: usize) {
        let height = usize::from(area.height);
        if length <= height || height < 2 {
            return;
        }
        let bar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .track_symbol(Some("│"))
            .thumb_symbol("┃")
            .track_style(self.look.dim());
        let mut state = ScrollbarState::new(length - height + 1).position(offset);
        bar.render(area, buf, &mut state);
    }
}

/// A block of that height, at least the lowest one.
pub fn eighth(part: f64) -> char {
    const EIGHTHS: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    EIGHTHS[((part.clamp(0.0, 1.0) * 8.0).round() as usize).max(1)]
}

/// One sign for each worker: how much it works, or `!` if it is in trouble. Several
/// workers share a sign if there are too many.
pub fn map(look: Look, node: &Node, width: usize) -> Line<'static> {
    let of_thread = |thread: &Thread| (word_of_thread(thread), thread.time.map(|t| t.works));
    let mut all: Vec<(Word, Option<f64>)> = workers(node).map(of_thread).collect();
    if !node.busy.is_empty() {
        // Only those in trouble are there.
        let busy = node.busy.iter().map(|busy| {
            let works = busy.map(|percent| f64::from(percent) / 100.0);
            (Word::Unknown, works)
        });
        let mut busy: Vec<_> = busy.collect();
        for thread in workers(node) {
            if let netanvil_proto::watch::Role::Worker(number) = thread.role {
                if let Some(cell) = busy.get_mut(usize::from(number)) {
                    *cell = of_thread(thread);
                }
            }
        }
        all = busy;
    }
    if all.is_empty() || width == 0 {
        return Line::default();
    }
    let sign = |group: &[(Word, Option<f64>)]| {
        let word = group.iter().map(|(word, _)| *word).min();
        if let Some(word) = word.filter(|word| word.is_trouble()) {
            return Span::styled("!", look.badge(look.trouble(word)));
        }
        let most = group.iter().filter_map(|(_, works)| *works);
        match most.reduce(f64::max) {
            Some(most) => {
                let style = look.solid().add_modifier(Modifier::DIM);
                Span::styled(eighth(most).to_string(), style)
            }
            None => Span::styled("·", look.dim()),
        }
    };
    Line::from_iter(all.chunks(all.len().div_ceil(width)).map(sign))
}

/// How a thread spent its time: it works, waits for its CPU (`░`), or is free.
pub fn time_bar(look: Look, time: Option<Time>, width: usize) -> Line<'static> {
    let Some(time) = time else {
        return Line::from(Span::styled(fmt::UNKNOWN, look.dim()));
    };
    let cells = |part: f64| (part * width as f64).round() as usize;
    let waits = cells(time.waits).max(usize::from(time.waits > 0.05));
    let waits = waits.min(width);
    let works = cells(time.works).min(width - waits);
    Line::from(vec![
        Span::styled(LYING.repeat(works), look.solid()),
        Span::styled("░".repeat(waits), look.gap()),
        Span::styled("·".repeat(width - works - waits), look.dim()),
    ])
}

/// Values over time, for a trend in one row.
pub fn spark(values: &[Option<f64>], most: f64) -> String {
    let sign = |v: &Option<f64>| v.map_or('·', |v| eighth(v / most.max(1e-9)));
    values.iter().map(sign).collect()
}

/// A number, `–` if it is unknown.
pub fn number(
    look: Look,
    value: Option<f64>,
    how: impl Fn(f64) -> String,
    is_bad: bool,
) -> Line<'static> {
    let style = match value {
        None => look.dim(),
        Some(_) if is_bad => look.bold(),
        Some(_) => Style::new(),
    };
    Line::from(Span::styled(fmt::known(value, how), style))
}

/// The parts of a chart, if there is room for them in its heading.
pub fn legend(look: Look, width: u16, solid: Style, parts: Legend) -> Vec<Span<'static>> {
    if width < 36 {
        return Vec::new();
    }
    let part = |sign, style, name: &str| {
        let name = Span::styled(format!(" {name}"), look.dim());
        [Span::styled(sign, style), name]
    };
    let waits = parts.waits.map(|name| part(" ▒", look.waits(), name));
    let mut line = Vec::from(part("  █", solid, parts.solid));
    line.extend(waits.into_iter().flatten());
    line.extend(part(" ░", look.gap(), parts.gap));
    line
}

/// What the signs of a chart mean.
#[derive(Clone, Copy)]
pub struct Legend {
    /// `█`
    pub solid: &'static str,
    /// `▒`, if there is any.
    pub waits: Option<&'static str>,
    /// `░`
    pub gap: &'static str,
}

impl Legend {
    pub fn new(solid: &'static str, gap: &'static str) -> Self {
        Self {
            solid,
            waits: None,
            gap,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_cut_by_the_columns_that_it_takes() {
        assert_eq!(pad("ab", 4), "ab  ");
        assert_eq!(pad("abcdef", 4), "abc…");
        // Two columns each.
        assert_eq!(pad("北京上海", 6), "北京… ");
        assert_eq!(width_of(&pad("北京上海", 6)), 6);
        let line = |text: &str| Line::from(text.to_string());
        assert_eq!(clip(line("a very long name"), 7), line("a very…"));
        assert_eq!(clip(line("short"), 7), line("short"));
        assert_eq!(clip(line("x"), 0).width(), 1);
    }

    #[test]
    fn text_is_wrapped_between_words() {
        assert_eq!(wrap("one two  three", 8), ["one two", "three"]);
        assert_eq!(wrap("abcdefghij kl", 4), ["abcd", "efgh", "ij", "kl"]);
        assert_eq!(wrap("", 8), [""]);
        // Not wider than there is room, whatever is in it.
        let odd = wrap("北京上海 \u{200b}x", 5);
        assert!(odd.iter().all(|line| width_of(line) <= 5), "{odd:?}");
    }

    #[test]
    fn the_least_important_columns_leave_first() {
        let columns = [
            left("a", 5, 0),
            right("b", 5, 2),
            right("c", 5, 1),
            left("", 0, 3),
        ];
        let shown = |width| fitting(&columns, width).0;
        assert_eq!(shown(40), [0, 1, 2, 3]);
        assert_eq!(fitting(&columns, 40).1, [5, 5, 5, 20]);
        assert_eq!(shown(22), [0, 1, 2]);
        assert_eq!(shown(15), [0, 2]);
        assert_eq!(shown(3), [0]);
    }
}
