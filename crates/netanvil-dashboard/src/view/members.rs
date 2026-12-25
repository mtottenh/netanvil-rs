//! The agents of a test, or the threads of an agent.

use netanvil_proto::live::{Node, Phase, Role, Snapshot, State, Thread};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

use super::parts::*;
use super::Page;
use crate::app::{Item, Order, Screen};
use crate::findings::{is_behind, is_low, word_of_thread, Word};
use crate::fmt;
use crate::model::{is_reduced, workers, Place};

/// Late requests and failures from which on a number stands out.
const TOO_LATE: f64 = 0.1;
const TOO_MANY: f64 = 0.05;

fn agents(now: &Snapshot) -> Vec<Column> {
    let names = now.nodes.iter().map(|node| width_of(&node.name));
    let threads = |node: &Node| node.busy.len().max(workers(node).count());
    let threads = now.nodes.iter().map(threads).max().unwrap_or(0);
    vec![
        left("", names.max().unwrap_or(0).clamp(9, 20) as u16, 0),
        left("", 7, 0),
        right("rate/s", 9, 1),
        right("done", 6, 3),
        right("late", 6, 2),
        right("p99, ms", 8, 4),
        right("failed", 7, 6),
        left("threads", threads.clamp(8, 16) as u16, 5),
        left("why, or trend", 0, 7),
    ]
}

fn threads(node: &Node) -> Vec<Column> {
    let cpus = node
        .threads
        .iter()
        .filter_map(|t| Some(width_of(t.cpus.as_deref()?)));
    let is_mine = |t: &Thread| {
        t.cpus
            .as_ref()
            .is_none_or(|cpus| cpus.parse::<u32>().is_ok())
    };
    let title = match node.threads.iter().all(is_mine) {
        true => "CPU",
        false => "CPUs",
    };
    let names = node.threads.iter().map(|t| width_of(&t.role.to_string()));
    vec![
        left("", names.max().unwrap_or(0).clamp(8, 12) as u16, 0),
        left("", 7, 0),
        // Which CPUs a thread has and who else is there explains most troubles, so
        // the first of them always stays.
        right(title, cpus.max().unwrap_or(0).clamp(4, 14) as u16, 0),
        left("█ works ░ waits", 16, 0),
        right("others", 7, 1),
        right("rate/s", 9, 3),
        right("late", 6, 2),
        right("p99, ms", 8, 4),
        left("who else is there", 18, 5),
        right("in flight", 10, 7),
        right("sent", 6, 6),
        left("why, or trend", 0, 8),
    ]
}

/// The columns of a list, with a sign at the one that gives the order.
fn sorted(mut columns: Vec<Column>, order: Order) -> Vec<Column> {
    let (title, marked) = match order {
        Order::Trouble | Order::Name => return columns,
        Order::Rate => ("rate/s", "rate/s▲"),
        Order::Late => ("late", "late▼"),
        Order::P99 => ("p99, ms", "p99, ms▼"),
    };
    for column in columns.iter_mut().filter(|column| column.title == title) {
        column.title = marked;
        // Others can go, but not this one.
        column.leaves = 0;
    }
    columns
}

impl Page<'_> {
    /// Why some of the members are not there.
    fn left_out(&self, node: Option<&Node>) -> Option<Line<'static>> {
        let (app, look) = (self.app, self.look);
        if app.screen == Screen::Members && !app.filter.is_empty() && !app.typing {
            return Some(Line::from(vec![
                Span::raw(" Only with "),
                Span::styled(format!("\"{}\"", app.filter), look.key()),
                Span::raw(". "),
                Span::styled("Esc", look.key()),
                Span::raw(" shows all."),
            ]));
        }
        let node = node.filter(|node| is_reduced(node))?;
        let text = match (app.back, node.state) {
            // The list says so.
            (Some(_), _) if !node.knows_threads() => return None,
            (Some(_), _) => " Of the older intervals, only threads in trouble are kept.",
            (_, State::Lost | State::Failed) => " Only threads in trouble are known.",
            _ => " More about its threads comes with its next report.",
        };
        Some(Line::from(Span::styled(text, look.dim())))
    }

    pub fn member_list(&self, area: Rect, buf: &mut Buffer) {
        let (app, look) = (self.app, self.look);
        if area.height < 2 {
            return;
        }
        let is_test = app.place == Place::Test;
        let what = if is_test { "Agents" } else { "Threads" };
        let node = app.place.node().and_then(|name| app.now()?.node(name));
        let (Some(now), true) = (app.now(), is_test || node.is_some()) else {
            heading(look, row(area, 0), buf, what, Vec::new(), "");
            return;
        };
        let mut area = area;
        if let Some(why) = self.left_out(node).filter(|_| area.height > 2) {
            let (line, rest) = split(area, 1);
            clip(why, line.width).render(line, buf);
            area = rest;
        }
        let members = app.members();
        let count = match app.order {
            Order::Name => format!(" {} by name", members.len()),
            _ => format!(" {}", members.len()),
        };
        let count = Span::styled(count, look.dim());
        let title = self.dated(what);
        heading(look, row(area, 0), buf, &title, vec![count], "");
        let columns = node.map_or_else(|| agents(now), threads);
        let columns = sorted(columns, app.order);
        if members.is_empty() {
            let text = match node.filter(|node| node.figures.done.is_some()) {
                None => "   no figures yet",
                Some(node) if !node.knows_threads() => "   nothing is known about them",
                Some(_) => "   none",
            };
            Span::styled(text, look.dim()).render(row(area, 1), buf);
            return;
        }
        let items: Vec<_> = members.into_iter().map(Item::Member).collect();
        self.table(area, buf, &columns, &items, |item, widths| {
            let Item::Member(place) = item else {
                return Vec::new();
            };
            let node = place.node().and_then(|name| now.node(name));
            match (node, place.thread()) {
                (Some(node), None) => self.of_agent(place, node, widths),
                (Some(node), Some(role)) => {
                    let thread = node.thread(role);
                    thread.map_or(Vec::new(), |thread| self.of_thread(place, thread, widths))
                }
                _ => Vec::new(),
            }
        });
    }

    /// Why this member is in trouble, or how its rate went.
    fn why(&self, place: &Place, width: u16) -> Line<'static> {
        let (app, look) = (self.app, self.look);
        if width == 0 {
            return Line::default();
        }
        if let Some(problem) = app.trouble_of(place) {
            let text = match (problem.place().thread(), place.thread()) {
                (Some(role), None) => format!("{role}: {}", problem.text),
                _ => problem.text,
            };
            return Line::from(text);
        }
        let last = app.index().map_or(0, |index| index + 1);
        let first = last.saturating_sub(usize::from(width).min(24));
        let moments = app.model.history.range(first..last);
        let sent: Vec<_> = moments.map(|moment| moment.figures(place)?.sent).collect();
        let most = sent.iter().flatten().copied().fold(0.0, f64::max);
        let style = look.good().add_modifier(Modifier::DIM);
        Line::from(Span::styled(spark(&sent, most * 2.0), style))
    }

    fn of_agent(&self, place: &Place, node: &Node, widths: &[u16]) -> Vec<Line<'static>> {
        let (app, look, f) = (self.app, self.look, &node.figures);
        let is_starting = app.now().is_some_and(|now| now.phase == Phase::Preparing);
        let word = match node.state {
            State::Preparing => Span::styled(" loads", look.dim()),
            State::Running if is_starting => Span::styled(" ready", look.good()),
            State::Draining => Span::styled(" waits", look.dim()),
            State::Finished => Span::styled(" done", look.dim()),
            _ => {
                let word = app.moment().map_or(Word::Unknown, |m| m.word(place));
                look.word(self.now(word))
            }
        };
        let interval = app.now().map_or(0.0, |now| now.interval);
        let failed = f.failed_by_target();
        vec![
            Line::from(Span::styled(node.name.clone(), look.bold())),
            Line::from(word),
            number(look, f.sent, |n| fmt::rate(n, 9), false),
            number(
                look,
                f.fulfilled(),
                fmt::part,
                is_low(f, app.figures_before(place), interval) || is_behind(f),
            ),
            number(
                look,
                f.late,
                fmt::part,
                f.late.is_some_and(|late| late > TOO_LATE),
            ),
            number(look, f.response.p99, |n| fmt::ms(Some(n)), false),
            number(
                look,
                failed,
                fmt::part,
                failed.is_some_and(|part| part > TOO_MANY),
            ),
            map(look, node, widths[7].into()),
            self.why(place, widths[8]),
        ]
    }

    fn of_thread(&self, place: &Place, thread: &Thread, widths: &[u16]) -> Vec<Line<'static>> {
        let (look, f) = (self.look, &thread.figures);
        let is_worker = thread.role != Role::Timer;
        let for_workers = |line| match is_worker {
            true => line,
            false => Line::default(),
        };
        let interval = self.app.now().map_or(0.0, |now| now.interval);
        let is_low = is_low(f, self.app.figures_before(place), interval);
        let others = thread.others.as_ref();
        let taken = others.map(|o| (o.programs + o.interrupts + o.stolen).min(1.0));
        let who = others.and_then(|others| others.users.first());
        let who = who.map_or(String::new(), |user| user.name.clone());
        let cpus = match &thread.cpus {
            Some(cpus) => Span::raw(cpus.clone()),
            None => Span::styled(fmt::UNKNOWN, look.dim()),
        };
        vec![
            Line::from(Span::styled(thread.role.to_string(), look.bold())),
            Line::from(look.word(self.now(word_of_thread(thread)))),
            Line::from(cpus),
            time_bar(look, thread.time, widths[3].into()),
            number(
                look,
                taken,
                fmt::part,
                taken.is_some_and(|part| part > TOO_MANY),
            ),
            number(look, f.sent, |n| fmt::rate(n, 9), false),
            number(
                look,
                f.late,
                fmt::part,
                f.late.is_some_and(|late| late > TOO_LATE),
            ),
            for_workers(number(look, f.response.p99, |n| fmt::ms(Some(n)), false)),
            Line::from(Span::styled(who, look.dim())),
            for_workers(number(
                look,
                f.in_flight.map(|n| n as f64),
                fmt::count,
                false,
            )),
            number(look, f.achieved(), fmt::part, is_low),
            self.why(place, widths[11]),
        ]
    }
}
