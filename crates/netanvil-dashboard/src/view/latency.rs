//! How long requests take, and where: at the target (`█`), in the client while they wait for a
//! connection (`▒`), or before that, because it starts them late (`░`).

use std::cell::Cell;

use netanvil_proto::watch::{Figures, Needs, Quantiles};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

use super::chart::{Bar, Chart};
use super::parts::*;
use super::Page;
use crate::app::Item;
use crate::findings::{awaited, capital, needs_of, waits_for_connections};
use crate::fmt;
use crate::model::Place;

type Pick = fn(&Quantiles) -> Option<f64>;
const QUANTILES: [(&str, Pick); 3] = [("p50", |q| q.p50), ("p90", |q| q.p90), ("p99", |q| q.p99)];

/// The parts of a latency. How the wait of the slowest requests was made up is not known, so it
/// is divided as that of all of them.
fn parts_of(f: &Figures, pick: Pick) -> Option<Bar> {
    let (solid, whole) = (pick(&f.service)?, pick(&f.response)?);
    let share = f.delays.and_then(|delays| {
        let connection = delays.connection?;
        let all = connection + delays.timer + delays.worker + delays.tasks;
        (all > 0.0).then(|| connection / all)
    });
    let waits = solid + share.unwrap_or(0.0) * (whole - solid).max(0.0);
    Some(Bar {
        solid,
        waits,
        whole,
    })
}

/// Whether so much of it is a wait for a connection that it is seen.
fn shows_waits(bar: Bar) -> bool {
    bar.waits - bar.solid > bar.whole * 0.01
}

impl Page<'_> {
    pub fn latency(&self, area: Rect, buf: &mut Buffer) {
        let is_high = area.height >= 30;
        let gap = |rest: Rect| if is_high { split(rest, 1).1 } else { rest };
        let (top, rest) = split(area, (area.height / 3).max(6));
        let shown = match area.width {
            110.. => &QUANTILES[..],
            76.. => &[QUANTILES[0], QUANTILES[2]],
            _ => &QUANTILES[2..],
        };
        let count = shown.len() as u16;
        let width = (area.width - 2 * (count - 1)) / count;
        for (i, (title, pick)) in shown.iter().enumerate() {
            let here = Rect {
                x: area.x + i as u16 * (width + 2),
                width,
                ..top
            };
            self.quantile(here, buf, title, *pick);
        }
        let (middle, members) = split(gap(rest), 6);
        if area.width >= 76 {
            let (numbers, delays) = beside(middle, area.width / 2 - 1);
            self.numbers(numbers, buf);
            self.delays(delays, buf);
        } else {
            self.numbers(middle, buf);
        }
        let notes = self.about_latencies();
        let (here, members) = split(members, notes.len() as u16);
        for (y, note) in (0..here.height).zip(notes) {
            clip(Line::from(note), here.width).render(row(here, y), buf);
        }
        let members = gap(members);
        if members.height >= 3 {
            self.bars(members, buf);
        }
    }

    fn quantile(&self, area: Rect, buf: &mut Buffer, title: &str, pick: Pick) {
        let (chart, parts) = self.latencies(area.width, pick);
        let title = format!("{title}, ms");
        self.chart(area, buf, &title, Some(parts), chart);
    }

    /// A chart of how long requests took, and what the parts of its bars are.
    pub fn latencies(&self, width: u16, pick: Pick) -> (Chart, Legend) {
        let place = &self.app.place;
        let have_waited = Cell::new(false);
        let series = self.series(width, |moment| {
            let bar = parts_of(moment.figures(place)?, pick)?;
            have_waited.set(have_waited.get() || shows_waits(bar));
            Some(bar)
        });
        let parts = self.legend_of(have_waited.get());
        (Chart::new(series, self.look.solid()), parts)
    }

    fn legend_of(&self, have_waited: bool) -> Legend {
        Legend {
            waits: have_waited.then_some("waited"),
            ..Legend::new(self.solid_part(), "late")
        }
    }

    /// Who needed the time from the start of a request to its end.
    fn solid_part(&self) -> &'static str {
        match self.app.model.about.no_answers {
            true => "from start",
            false => "target",
        }
    }

    /// What the numbers do not say by themselves.
    fn about_latencies(&self) -> Vec<String> {
        const WORTH_A_LINE: f64 = 0.001;
        let Some(f) = self.app.figures() else {
            return Vec::new();
        };
        let waiting = f.waiting.zip(f.in_flight);
        let waiting = waiting.filter(|_| waits_for_connections(f));
        let waiting = waiting.map(|(waiting, all)| {
            let part = fmt::part(waiting as f64 / all as f64);
            let what = awaited(needs_of(&self.app.model.about, f));
            format!(
                " {part} of those in flight wait for a {what}, and are not in these figures yet"
            )
        });
        let unanswered = f.unanswered_part().filter(|part| *part >= WORTH_A_LINE);
        let unanswered = unanswered.map(|part| {
            let part = fmt::part(part);
            format!(" {part} got no answer: slower than all of these, and not in the percentiles")
        });
        waiting.into_iter().chain(unanswered).collect()
    }

    fn numbers(&self, area: Rect, buf: &mut Buffer) {
        let look = self.look;
        let title = if self.app.back.is_some() {
            "Then, ms"
        } else {
            "Now, ms"
        };
        heading(look, row(area, 0), buf, title, Vec::new(), "");
        let body = split(area, 1).1;
        let head = format!(" {:<14}{:>7}{:>7}{:>7}", "", "p50", "p90", "p99");
        Span::styled(head, look.dim()).render(row(body, 0), buf);
        let f = self.app.figures();
        let of = |quantiles: Option<Quantiles>, pick: Pick| pick(&quantiles?);
        let response = f.map(|f| f.response);
        let service = f.map(|f| f.service);
        let gap = |pick| {
            let (whole, target) = (of(response, pick)?, of(service, pick)?);
            Some((whole - target).max(0.0))
        };
        let lines = [
            (
                "From due".to_string(),
                QUANTILES.map(|q| of(response, q.1)),
                look.bold(),
            ),
            (
                capital(self.solid_part()),
                QUANTILES.map(|q| of(service, q.1)),
                look.solid(),
            ),
            (
                "Waited here".into(),
                QUANTILES.map(|q| gap(q.1)),
                look.gap(),
            ),
        ];
        for (y, (what, values, style)) in lines.into_iter().enumerate() {
            let mut line = vec![Span::raw(format!(" {what:<14}"))];
            let values = values.map(|value| format!("{:>7}", fmt::ms(value)));
            line.extend(values.map(|text| Span::styled(text, style)));
            Line::from(line).render(row(body, y as u16 + 1), buf);
        }
    }

    /// Where requests wait before they are sent.
    fn delays(&self, area: Rect, buf: &mut Buffer) {
        let look = self.look;
        let title = "Waited here";
        heading(look, row(area, 0), buf, title, Vec::new(), "mean, ms");
        let body = split(area, 1).1;
        let delays = self.app.figures().and_then(|f| f.delays);
        let lines = [
            ("for the timer", delays.map(|d| d.timer), "░"),
            ("for a busy worker", delays.map(|d| d.worker), "░"),
            ("for others in it", delays.map(|d| d.tasks), "░"),
            (
                // Nobody knows how long they wait for a stream.
                match self.app.model.about.needs {
                    Needs::UdpSocket | Needs::DnsSocket => "for a socket",
                    _ => "for a connection",
                },
                delays.and_then(|d| d.connection),
                "▒",
            ),
        ];
        let most = lines.iter().filter_map(|line| line.1).fold(1.0, f64::max);
        let bar = f64::from(area.width.saturating_sub(29));
        for (y, (what, delay, sign)) in lines.into_iter().enumerate() {
            let cells = delay.map_or(0.0, |delay| (delay / most * bar).round());
            let line = Line::from(vec![
                Span::raw(format!(" {what:<18}{:>7} ", fmt::ms(delay))),
                Span::styled(
                    sign.repeat(cells as usize),
                    match sign {
                        "▒" => look.waits(),
                        _ => look.gap(),
                    },
                ),
            ]);
            line.render(row(body, y as u16), buf);
        }
        let longest = fmt::ms(delays.map(|delays| delays.longest));
        let text = format!(" {:<18}{longest:>7}", "longest");
        Span::styled(text, look.dim()).render(row(body, 4), buf);
    }

    /// The same bar for each agent or thread: is one of them slow, or all?
    fn bars(&self, area: Rect, buf: &mut Buffer) {
        let (app, look) = (self.app, self.look);
        let what = match app.place {
            Place::Test => "p99 of each agent",
            _ => "p99 of each thread",
        };
        heading(look, row(area, 0), buf, what, Vec::new(), "");
        let Some(moment) = app.moment() else { return };
        let items = app.items();
        let of = |item: &Item| match item {
            Item::Member(place) => {
                let f = moment.figures(place)?;
                Some((place.name(), parts_of(f, |q| q.p99), f.response.p99))
            }
            _ => None,
        };
        let most = items.iter().filter_map(|item| of(item)?.2);
        let most = most.fold(1.0, f64::max);
        let names = items.iter().filter_map(|item| Some(width_of(&of(item)?.0)));
        let names = names.max().unwrap_or(0).clamp(12, 24) as u16;
        let mut bars = items.iter().filter_map(|item| of(item)?.1);
        let parts = match (self.solid_part(), bars.any(shows_waits)) {
            ("target", true) => "█ target ▒ waited ░ late",
            ("target", false) => "█ target ░ late",
            (_, true) => "█ from start ▒ waited ░ late",
            (_, false) => "█ from start ░ late",
        };
        let columns = [left("", names, 0), right("ms", 8, 0), left(parts, 0, 0)];
        self.table(area, buf, &columns, &items, |item, widths| {
            let Some((name, bar, response)) = of(item) else {
                return Vec::new();
            };
            let room = f64::from(widths[2].saturating_sub(1));
            let cells = |ms: f64| (ms / most * room).round() as usize;
            let whole = response.map_or(0, cells);
            let solid = bar.map_or(0, |bar| cells(bar.solid)).min(whole);
            // As in the charts: a gap that matters is always there.
            let gap = bar.map_or(0.0, |bar| bar.whole - bar.solid);
            let of_connection = bar.map_or(0.0, |bar| bar.waits - bar.solid) / gap.max(1e-9);
            let matters = response.is_some_and(|response| gap > response * 0.01);
            let gap = if matters { (whole - solid).max(1) } else { 0 };
            let waits = (of_connection * gap as f64).round() as usize;
            vec![
                Line::from(Span::styled(name, look.bold())),
                number(look, response, |n| fmt::ms(Some(n)), false),
                Line::from(vec![
                    Span::styled(LYING.repeat(solid), look.solid()),
                    Span::styled("▒".repeat(waits), look.waits()),
                    Span::styled("░".repeat(gap - waits), look.gap()),
                ]),
            ]
        });
    }
}
