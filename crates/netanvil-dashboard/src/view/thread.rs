//! One thread: what is wrong with it, how it spends its time, who else uses its CPU,
//! and how it differs from the others that do the same.

use netanvil_proto::watch::{Figures, Needs, Node, Others, Role, State, Thread};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

use super::chart::{Bar, Chart};
use super::parts::*;
use super::Page;
use crate::findings::{capital, cpus_of, word_of_thread, Word};
use crate::fmt;
use crate::model::{is_reduced, median, workers};

/// How to get a figure, how to write it, and whether more of it is bad.
type Compared = (&'static str, fn(&Figures) -> Option<f64>, Style2, bool);
type Style2 = fn(f64) -> String;

const COMPARED: [Compared; 10] = [
    ("requests/s", |f| f.sent, |n| fmt::rate(n, 16), false),
    ("started more than 1 ms late", |f| f.late, fmt::part, true),
    ("p99 from when it was due, ms", |f| f.response.p99, ms, true),
    ("p99 at the target, ms", |f| f.service.p99, ms, true),
    (
        "waited for the timer, ms",
        |f| Some(f.delays?.timer),
        ms,
        true,
    ),
    (
        "waited for this worker, ms",
        |f| Some(f.delays?.worker),
        ms,
        true,
    ),
    (
        "waited for others in it, ms",
        |f| Some(f.delays?.tasks),
        ms,
        true,
    ),
    (CONNECTION, |f| f.delays?.connection, ms, true),
    ("in flight", |f| Some(f.in_flight? as f64), fmt::count, true),
    (WAITING, |f| Some(f.waiting? as f64), fmt::count, true),
];

/// Only there if some did.
const CONNECTION: &str = "waited for a connection, ms";
/// Only there if some do.
const WAITING: &str = "of these, wait for a connection";

/// Those that say something about this one. The timer thread sends nothing itself.
fn compared(thread: &Thread) -> Vec<Compared> {
    let rows = COMPARED.into_iter().filter(|(what, pick, ..)| {
        let own = pick(&thread.figures);
        match [CONNECTION, WAITING].contains(what) {
            true => own.is_some_and(|n| n >= LEAST),
            false => thread.role != Role::Timer || own.is_some(),
        }
    });
    rows.collect()
}

fn ms(value: f64) -> String {
    fmt::ms(Some(value))
}

/// Less than this is not worth a line.
const LEAST: f64 = 0.005;

/// Who used the CPUs of a thread, most first.
fn users(others: &Others) -> Vec<(String, f64)> {
    let known: f64 = others.users.iter().map(|user| user.part).sum();
    let users = others
        .users
        .iter()
        .map(|user| (user.name.clone(), user.part));
    let rest = match others.users.is_empty() {
        true => "other threads and programs",
        false => "others",
    };
    let more = [
        (rest, others.programs - known),
        ("interrupts", others.interrupts),
        ("the hypervisor", others.stolen),
    ];
    let more = more.map(|(name, part)| (name.to_string(), part));
    let mut users: Vec<_> = users
        .chain(more)
        .filter(|(_, part)| *part >= LEAST)
        .collect();
    users.sort_by(|a, b| b.1.total_cmp(&a.1));
    users
}

impl Page<'_> {
    pub fn thread(&self, area: Rect, buf: &mut Buffer) {
        let (app, look) = (self.app, self.look);
        let place = &app.place;
        let node = place.node().and_then(|name| app.now()?.node(name));
        let thread = place.thread().and_then(|role| node?.thread(role));
        let (Some(node), Some(thread)) = (node, thread) else {
            let text = match (app.back, node.is_some_and(Node::knows_threads)) {
                (Some(_), true) => {
                    "   It had no trouble. Such details are only kept for the latest intervals."
                }
                (Some(_), false) => "   Nothing is known about it from this time.",
                (None, _) => "   Its figures come with the next report.",
            };
            Span::styled(text, look.dim()).render(row(area, 1), buf);
            return;
        };

        // What is wrong, and what helps.
        let problem = app.trouble_of(place);
        let width = usize::from(area.width).saturating_sub(10).min(110);
        let word = self.now(word_of_thread(thread));
        let text = match (&problem, self.ago()) {
            (Some(problem), _) => wrap(&problem.advice, width),
            (None, Some(ago)) => vec![format!(
                "{} it kept up. There is no news since.",
                capital(&ago)
            )],
            (None, None) if word == Word::Unknown => vec![match node.state {
                State::Silent | State::Lost => "not known while the agent does not answer".into(),
                _ => "no figures yet".into(),
            }],
            (None, None) => vec!["It keeps up: its requests start on time.".into()],
        };
        let height = text.len() as u16 + u16::from(problem.is_some());
        let (top, rest) = split(area, height.min(area.height / 3).max(1));
        let sign = Rect {
            x: top.x + 1,
            width: 8,
            ..row(top, 0)
        };
        look.word(word).render(sign, buf);
        let title = problem.map(|problem| {
            let since = format!(", since {}", fmt::clock(problem.since));
            Line::from(vec![
                Span::styled(capital(&problem.text), look.bold()),
                Span::styled(since, look.dim()),
            ])
        });
        let lines = title.into_iter().chain(text.into_iter().map(Line::from));
        let goes_on = height > top.height;
        for (y, mut line) in (0..top.height).zip(lines) {
            if goes_on && y + 1 == top.height {
                line.push_span(" …");
            }
            let here = from(row(top, y), 9);
            clip(line, here.width.saturating_sub(1)).render(here, buf);
        }

        let is_wide = area.width >= 76;
        let is_high = area.height >= 30;
        let rest = if area.height > 24 {
            split(rest, 1).1
        } else {
            rest
        };
        let (times, mut rest) = split(rest, if is_high { 7 } else { 5 });
        if is_wide {
            let (a, b) = beside(times, times.width / 2 - 1);
            self.its_time(a, buf, thread);
            self.who_else(b, buf, thread);
        } else {
            // One below the other, if there is room.
            self.its_time(split(times, 4).0, buf, thread);
            let (more, below) = split(rest, 5);
            self.who_else(more, buf, thread);
            rest = below;
        }
        let compared = 1 + compared(thread).len() as u16;
        if is_high {
            let height = rest.height.saturating_sub(compared + 6).clamp(6, 14);
            let (chart, below) = split(rest, height);
            let (a, b) = match is_wide {
                true => beside(chart, chart.width / 2 - 1),
                false => (chart, Rect::default()),
            };
            self.time_chart(a, buf);
            if b.width > 0 {
                self.rate_chart(b, buf);
            }
            rest = split(below, 1).1;
        }
        let (table, log) = split(rest, compared.min(rest.height));
        self.compared(table, buf, node, thread);
        let log = if log.height > 12 {
            split(log, 1).1
        } else {
            log
        };
        if log.height >= 2 {
            self.latest_lines(log, buf);
        }
    }

    fn its_time(&self, area: Rect, buf: &mut Buffer, thread: &Thread) {
        let look = self.look;
        let cpus = match &thread.cpus {
            Some(_) => format!("on {}", cpus_of(thread)),
            None => String::new(),
        };
        heading(look, row(area, 0), buf, "Last interval", Vec::new(), &cpus);
        let body = split(area, 1).1;
        let Some(time) = thread.time else {
            Span::styled(" –", look.dim()).render(row(body, 0), buf);
            return;
        };
        // The thread does not know of these, but nobody can use the CPU meanwhile.
        let others = thread.others.as_ref();
        let taken = others.map_or(0.0, |others| others.interrupts + others.stolen);
        let free = (1.0 - time.works - time.waits - taken).max(0.0);
        let bar = usize::from(area.width).saturating_sub(26);
        let cells = |part: f64| ((part * bar as f64).round() as usize).max((part > LEAST).into());
        let lines = [
            ("works", time.works, LYING, look.solid()),
            ("waits for a CPU", time.waits, "░", look.gap()),
            ("free", free, "·", look.dim()),
        ];
        for (y, (what, part, sign, style)) in lines.into_iter().enumerate() {
            let line = Line::from(vec![
                Span::raw(format!(" {what:<16}{:>6}  ", fmt::part(part))),
                Span::styled(sign.repeat(cells(part)), style),
            ]);
            line.render(row(body, y as u16), buf);
        }
    }

    /// What else ran on the CPUs of this thread.
    fn who_else(&self, area: Rect, buf: &mut Buffer, thread: &Thread) {
        let look = self.look;
        if area.height == 0 {
            return;
        }
        let title = format!("Who else is on {}", cpus_of(thread));
        heading(look, row(area, 0), buf, &title, Vec::new(), "of its time");
        let body = split(area, 1).1;
        let Some(others) = &thread.others else {
            Span::styled(" –", look.dim()).render(row(body, 0), buf);
            return;
        };
        let sibling = others.sibling.as_ref().map(|sibling| {
            let several = sibling.cpus.contains(|c: char| !c.is_ascii_digit());
            let cpus = if several { "CPUs" } else { "CPU" };
            (format!("{cpus} {}, same core", sibling.cpus), sibling.busy)
        });
        let users = users(others);
        let room = usize::from(body.height).saturating_sub(sibling.iter().count());
        let bar = usize::from(area.width).saturating_sub(33).clamp(6, 24);
        let name = usize::from(area.width).saturating_sub(bar + 11);
        let line = |(who, part): (String, f64), style: Style, sign: &str| {
            let cells = (part.min(1.0) * bar as f64).round() as usize;
            Line::from(vec![
                Span::raw(format!(" {} {:>6}  ", pad(&who, name), fmt::part(part))),
                Span::styled(sign.repeat(cells.max(1)), style),
            ])
        };
        let mut lines: Vec<_> = match users.is_empty() {
            true => vec![Line::from(Span::styled(" nobody", look.dim()))],
            false => {
                let shown = users.into_iter().take(room);
                shown.map(|user| line(user, look.gap(), LYING)).collect()
            }
        };
        // It does not take the CPU, but makes it slower.
        lines.extend(sibling.map(|sibling| line(sibling, look.dim(), "·")));
        for (y, line) in lines.into_iter().enumerate() {
            line.render(row(body, y as u16), buf);
        }
    }

    fn time_chart(&self, area: Rect, buf: &mut Buffer) {
        let place = &self.app.place;
        let series = self.series(area.width, |moment| {
            let time = moment.thread(place)?.time?;
            Some(Bar::new(time.works, time.works + time.waits))
        });
        let chart = Chart {
            top: Some(1.0),
            number: fmt::part,
            ..Chart::new(series, self.look.solid())
        };
        self.chart(
            area,
            buf,
            "Its time",
            Some(Legend::new("works", "waits")),
            chart,
        );
    }

    fn compared(&self, area: Rect, buf: &mut Buffer, node: &Node, thread: &Thread) {
        let look = self.look;
        let others: Vec<_> = workers(node).filter(|t| t.role != thread.role).collect();
        let is_worker = thread.role != Role::Timer;
        let compares = is_worker && !others.is_empty() && !is_reduced(node);
        let title = match compares {
            true => format!("Compared with the other {} workers", others.len()),
            false => "Its requests".into(),
        };
        heading(look, row(area, 0), buf, &title, Vec::new(), "");
        let body = split(area, 1).1;
        // Where the numbers end.
        let columns = [48u16, 60];
        if compares {
            let titles = [("this one", columns[0]), ("the others", columns[1])];
            for (title, end) in titles.into_iter().filter(|(_, end)| *end < area.width) {
                let title = format!(" {title} ");
                let width = width_of(&title) as u16;
                let here = Rect {
                    width,
                    ..from(row(area, 0), end + 1 - width)
                };
                Span::styled(title, look.dim()).render(here, buf);
            }
        }
        for (y, (what, pick, how, more_is_bad)) in compared(thread).into_iter().enumerate() {
            let here = row(body, y as u16);
            if here.height == 0 {
                break;
            }
            let own = pick(&thread.figures);
            let usual = others.iter().filter_map(|thread| pick(&thread.figures));
            let usual = median(usual).filter(|_| compares);
            let what = match (what, self.app.model.about.needs) {
                (WAITING, Needs::UdpSocket | Needs::DnsSocket) => "of these, wait for a socket",
                (CONNECTION, Needs::UdpSocket | Needs::DnsSocket) => "waited for a socket, ms",
                ("p99 at the target, ms", _) if self.app.model.about.no_answers => {
                    "p99 from its start, ms"
                }
                (what, _) => what,
            };
            Span::styled(format!(" {what}"), look.dim()).render(here, buf);
            let is_odd = own
                .zip(usual)
                .is_some_and(|(own, usual)| match more_is_bad {
                    true => own > usual * 2.0 && own - usual > 0.05,
                    false => own < usual * 0.95,
                });
            let mut put = |text: String, end: u16, style| {
                let width = width_of(&text) as u16;
                if end < here.width {
                    let place = Rect {
                        width,
                        ..from(here, end.saturating_sub(width))
                    };
                    Span::styled(text, style).render(place, buf);
                }
            };
            let style = if is_odd { look.bold() } else { Style::new() };
            put(fmt::known(own, how), columns[0], style);
            if compares {
                put(fmt::known(usual, how), columns[1], Style::new());
            }
            if let (Some(own), Some(usual), true) = (own, usual, is_odd) {
                let text = match own / usual {
                    ratio if ratio < 1.0 => format!("  {} of that", fmt::part(ratio)),
                    ratio if ratio < 1000.0 => format!("  {ratio:.0} times as much"),
                    _ => "  far more".into(),
                };
                let here = from(here, columns[1]);
                clip(Line::from(Span::styled(text, look.bold())), here.width).render(here, buf);
            }
        }
    }
}
