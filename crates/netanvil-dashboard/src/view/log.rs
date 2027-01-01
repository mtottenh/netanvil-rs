//! What the test has said: the lines of this place, with a search.

use netanvil_proto::log::Level;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

use super::parts::*;
use super::{Look, Page};
use crate::app::{name_of_level, place_of, Item, Row};
use crate::fmt;
use crate::model::Place;

/// The text with the words of the filter marked.
fn marked(look: Look, text: &str, filter: &str) -> Vec<Span<'static>> {
    let lower = text.to_lowercase();
    // Positions only fit if lower case has the same length.
    if filter.is_empty() || lower.len() != text.len() {
        return vec![Span::raw(text.to_string())];
    }
    let mut marks = vec![false; text.len()];
    let filter = filter.to_lowercase();
    for word in filter
        .split_whitespace()
        .filter(|word| !word.starts_with('!'))
    {
        for (at, found) in lower.match_indices(word) {
            marks[at..at + found.len()].fill(true);
        }
    }
    let mut spans: Vec<(String, bool)> = Vec::new();
    for (i, c) in text.char_indices() {
        match spans.last_mut() {
            Some((span, mark)) if *mark == marks[i] => span.push(c),
            _ => spans.push((c.to_string(), marks[i])),
        }
    }
    let style = look.key().add_modifier(Modifier::UNDERLINED);
    let spans = spans.into_iter().map(|(text, mark)| match mark {
        true => Span::styled(text, style),
        false => Span::raw(text),
    });
    spans.collect()
}

impl Page<'_> {
    /// One row, without what is clear from the place that is shown.
    pub fn line(&self, row: &Row, filter: &str, width: u16) -> Line<'static> {
        let (app, look) = (self.app, self.look);
        let Some(line) = app.model.line(row.line) else {
            return Line::default();
        };
        let level = format!("{:<5} ", name_of_level(line.level));
        let mut spans = vec![
            Span::styled(format!(" {:>6} ", fmt::clock(line.at)), look.dim()),
            Span::styled(level, look.level(line.level)),
        ];
        if app.place == Place::Test {
            let node = match (&row.nodes[..], line.noticed) {
                ([], Some(_)) => "all".into(),
                ([], None) => line.writer().into(),
                ([one], _) => one.clone(),
                (several, _) => format!("{} agents", several.len()),
            };
            spans.push(Span::styled(format!("{} ", pad(&node, 9)), look.bold()));
        }
        if app.place.thread().is_none() {
            let thread = match &row.threads[..] {
                [] => String::new(),
                [one] => one.to_string(),
                several => format!("{} threads", several.len()),
            };
            spans.push(Span::styled(format!("{thread:<10} "), look.dim()));
        }
        if let Some(word) = line.noticed.filter(|word| word.is_trouble()) {
            spans.push(look.word(word));
            spans.push(Span::raw(" "));
        }
        // It would name one of them only.
        let text = match (row.about.len(), line.text.split_once(": ")) {
            (2.., Some((_, text))) => format!("{} agents: {text}", row.about.len()),
            _ => line.text.clone(),
        };
        spans.extend(marked(look, &text, filter));
        if row.lines == 1 {
            return clip(Line::from(spans), width);
        }
        // The count is there also if the text is cut.
        let count = format!(" ×{}", row.lines);
        let room = width.saturating_sub(width_of(&count) as u16);
        let mut line = clip(Line::from(spans), room);
        line.push_span(Span::styled(count, look.key()));
        line
    }

    pub fn log(&self, area: Rect, buf: &mut Buffer) {
        let (app, look) = (self.app, self.look);
        let rows = app.rows();
        let count: usize = rows.iter().map(|row| row.lines).sum();
        let all = app
            .model
            .log
            .iter()
            .filter(|l| app.is_about_here(l))
            .count();
        let chosen = match app.current() {
            Some(Item::Line(number)) => rows.iter().position(|row| row.line == number),
            _ => None,
        };
        let level = match app.level {
            Level::Error => "errors",
            Level::Warn => "warnings and errors",
            Level::Info => "info and above",
            Level::Debug | Level::Trace => "everything",
        };
        let place = format!(" of {}   ", app.place.name());
        let mut more = vec![
            Span::styled(place, look.bold()),
            Span::styled(level, look.key()),
        ];
        if !app.log_filter.is_empty() {
            more.push(Span::raw("   with "));
            more.push(Span::styled(format!("\"{}\"", app.log_filter), look.key()));
        }
        let state = match (chosen, app.back) {
            (None, None) => "follows the end",
            _ => "stands still",
        };
        let state = format!("{count} of {all} lines, {state}");
        heading(look, row(area, 0), buf, "Log", more, &state);
        let mut body = split(area, 1).1;
        if let Some(chosen) = chosen.map(|at| &rows[at]) {
            body = self.in_full(body, buf, chosen);
        }
        let height = usize::from(body.height);
        self.rows.set(self.rows.get().max(height));
        if rows.is_empty() {
            let text = match all {
                0 => "   Nothing has been said here yet.".to_string(),
                _ => format!(
                    "   No line matches. {all} are hidden: Esc clears the search, d shows every \
                     level."
                ),
            };
            let text = Line::from(Span::styled(text, look.dim()));
            clip(text, body.width).render(row(body, 0), buf);
            return;
        }
        let end = rows.len().saturating_sub(height);
        let offset = chosen.map_or(end, |at| at.saturating_sub(height / 2).min(end));
        for (y, one) in rows.iter().enumerate().skip(offset).take(height) {
            let here = row(body, (y - offset) as u16);
            let line = self.line(one, &app.log_filter, here.width.saturating_sub(1));
            line.render(here, buf);
            if Some(y) == chosen {
                mark(here, buf);
            }
        }
        self.scrollbar(body, buf, rows.len(), offset);
    }

    /// The chosen line below the others, as it may be too long for its row. Returns
    /// what is left for these.
    fn in_full(&self, area: Rect, buf: &mut Buffer, chosen: &Row) -> Rect {
        let (app, look) = (self.app, self.look);
        let Some(line) = app.model.line(chosen.line) else {
            return area;
        };
        let text = wrap(&line.text, usize::from(area.width).saturating_sub(4));
        let height = (text.len() as u16 + 2).min(area.height / 2);
        let (list, detail) = split(area, area.height - height);
        let place = place_of(line);
        let name = match &place {
            Some(Place::Thread(node, role)) if app.model.about.on_agents => {
                format!("{node} › {role}")
            }
            Some(place) => place.name(),
            None => line.writer().into(),
        };
        let (name, end) = match chosen.lines {
            1 if place.is_some_and(|place| place != app.place) => {
                let end = format!("Enter opens {name}");
                (name, end)
            }
            1 => (name, String::new()),
            n => (
                format!("the first of {n} such lines"),
                "Enter unfolds them".into(),
            ),
        };
        let title = format!("{} {}", fmt::clock(line.at), name_of_level(line.level));
        let name = vec![Span::raw(format!("  {name}"))];
        heading(look, row(detail, 0), buf, &title, name, &end);
        for (y, text) in text.into_iter().enumerate() {
            let mut spans = vec![Span::raw("  ")];
            spans.extend(marked(look, &text, &app.log_filter));
            Line::from(spans).render(row(detail, y as u16 + 1), buf);
        }
        list
    }
}
