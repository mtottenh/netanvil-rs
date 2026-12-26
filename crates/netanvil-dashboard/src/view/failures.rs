//! What failed, since when, and who sees it: all agents, or only some.

use netanvil_proto::watch::{Kind, Node, Phase};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

use super::chart::{Bar, Chart};
use super::parts::*;
use super::Page;
use crate::app::Item;
use crate::findings::{meaning_of, name_of};
use crate::fmt;
use crate::model::Place;

const COLUMNS: [Column; 6] = [
    left("", 15, 0),
    right("per second", 11, 0),
    right("of all", 7, 1),
    right("in total", 11, 2),
    left("seen by", 19, 3),
    left("trend", 0, 4),
];

impl Page<'_> {
    pub fn failures(&self, area: Rect, buf: &mut Buffer) {
        let (app, look) = (self.app, self.look);
        heading(look, row(area, 0), buf, "What failed", Vec::new(), "");
        let (table, rest) = split(area, 1 + Kind::ALL.len() as u16);
        self.table(table, buf, &COLUMNS, &app.items(), |item, _| match item {
            Item::Kind(kind) => self.of_kind(*kind),
            _ => Vec::new(),
        });

        // More about the chosen one.
        let kind = match app.current() {
            Some(Item::Kind(kind)) => kind,
            _ => Kind::ALL[0],
        };
        let (words, rest) = split(rest, 1);
        let meaning = Span::styled(format!("  {}", meaning_of(kind)), look.dim());
        let used = meaning.width() as u16;
        clip(Line::from(meaning), words.width).render(words, buf);
        // As in the result.
        let since = "in total: after warm-up ";
        let width = since.len() as u16;
        if app.model.about.warmup.is_some() && words.width > used + width {
            let since = Span::styled(since, look.dim());
            since.render(from(words, words.width - width), buf);
        }
        if rest.height < 4 {
            return;
        }
        let style = match kind.is_of_target() {
            true => look.bad(),
            false => look.gap(),
        };
        let (a, b) = match app.place == Place::Test && rest.width >= 76 {
            true => beside(rest, rest.width / 2 - 1),
            false => (rest, Rect::default()),
        };
        let series = self.series(a.width, |moment| {
            let failed = moment.figures(&app.place)?.failed(kind)?;
            Some(Bar::new(failed.per_sec, failed.per_sec))
        });
        let title = format!("{}, per second", name_of(kind));
        self.chart(a, buf, &title, None, Chart::new(series, style));
        if b.width > 0 {
            self.where_from(b, buf, kind, style);
        }
    }

    fn of_kind(&self, kind: Kind) -> Vec<Line<'static>> {
        let (app, look) = (self.app, self.look);
        let f = app.figures();
        let failed = f.and_then(|f| f.failed(kind));
        let per_sec = failed.map(|failed| failed.per_sec);
        let is_there = per_sec.is_some_and(|n| n > 0.0);
        // Of everything that should have been sent.
        let all = f.and_then(|f| f.asked.or(f.done)).filter(|all| *all > 0.0);
        let part = per_sec.zip(all).map(|(n, all)| n / all);
        let last = app.index().map_or(0, |index| index + 1);
        let moments = app.model.history.range(last.saturating_sub(24)..last);
        let trend: Vec<_> = moments
            .map(|moment| Some(moment.figures(&app.place)?.failed(kind)?.per_sec))
            .collect();
        let most = trend.iter().flatten().copied().fold(0.0, f64::max);
        let trend = match most > 0.0 {
            true => spark(&trend, most),
            false => String::new(),
        };
        let name = if is_there { look.bold() } else { look.dim() };
        let style = if kind.is_of_target() {
            look.bad()
        } else {
            look.warn()
        };
        let is_counted = app.now().is_some_and(|now| now.phase != Phase::Warmup);
        let total = failed.filter(|_| is_counted);
        let total = total.map(|failed| failed.total as f64);
        vec![
            Line::from(Span::styled(name_of(kind), name)),
            number(look, per_sec, fmt::per_sec, is_there),
            number(look, part, fmt::part, part.is_some_and(|part| part > 0.05)),
            number(look, total, |n| fmt::count_in(n, 11), false),
            Line::from(self.seen_by(kind)),
            Line::from(Span::styled(trend, style)),
        ]
    }

    /// Whether the reason is at the target or at an agent shows in who sees it.
    fn seen_by(&self, kind: Kind) -> String {
        let app = self.app;
        let Some(now) = app.now().filter(|_| app.place == Place::Test) else {
            return String::new();
        };
        let running = now.nodes.iter().filter(|node| node.figures.done.is_some());
        let running: Vec<_> = running.collect();
        let sees = |node: &&&Node| {
            let f = &node.figures;
            let failed = f.failed(kind).map_or(0.0, |failed| failed.per_sec);
            failed > 0.0 && failed > f.done.unwrap_or(0.0) * 0.01
        };
        let seen: Vec<_> = running.iter().filter(sees).collect();
        match seen.len() {
            0 => String::new(),
            1 => format!("only {}", seen[0].name),
            n if n == running.len() => format!("all {n} agents"),
            n => format!("{n} of {} agents", running.len()),
        }
    }

    fn where_from(&self, area: Rect, buf: &mut Buffer, kind: Kind, style: Style) {
        let look = self.look;
        let title = "By agent, most first";
        heading(look, row(area, 0), buf, title, Vec::new(), "per second");
        let Some(now) = self.app.now() else { return };
        let of = |node: &Node| node.figures.failed(kind).map(|failed| failed.per_sec);
        let mut nodes: Vec<_> = now
            .nodes
            .iter()
            .map(|node| (&node.name, of(node)))
            .collect();
        nodes.sort_by(|a, b| b.1.unwrap_or(-1.0).total_cmp(&a.1.unwrap_or(-1.0)));
        let most = nodes.iter().filter_map(|node| node.1).fold(1e-9, f64::max);
        let names = nodes.iter().map(|(name, _)| width_of(name)).max();
        let names = names.unwrap_or(0).clamp(10, 20);
        let room = f64::from(area.width.saturating_sub(names as u16 + 12));
        let body = split(area, 1).1;
        for (y, (name, per_sec)) in nodes.into_iter().enumerate().take(body.height.into()) {
            let cells = (per_sec.unwrap_or(0.0) / most * room).round() as usize;
            let number = fmt::known(per_sec, fmt::per_sec);
            let line = Line::from(vec![
                Span::raw(format!(" {}{number:>8}  ", pad(name, names))),
                Span::styled(LYING.repeat(cells), style),
            ]);
            line.render(row(body, y as u16), buf);
        }
    }
}
