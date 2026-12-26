//! Is it going well, and if not, where is the trouble? For a test and for an agent.

use netanvil_proto::log::Level;
use netanvil_proto::watch::{Kind, Node, Phase, Role, Snapshot, State};
use netanvil_types::ControllerType;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

use super::chart::{Bar, Chart};
use super::parts::*;
use super::Page;
use crate::app::{App, Item};
use crate::findings::{
    awaited, catches_up, is_low, may_be_unsent, needs_of, of_target, seconds,
    waits_for_connections, word_of_thread, Problem, Side, Word,
};
use crate::fmt;
use crate::model::{median, Place};

/// The name of a place, as seen from here.
fn path(app: &App, place: &Place) -> String {
    match place {
        Place::Test => "all".into(),
        Place::Thread(node, role) if app.place == Place::Test => format!("{node} › {role}"),
        place => place.name(),
    }
}

/// How each worker of a node is, also of those that are not there because they have
/// no trouble.
fn words_of_threads(node: &Node) -> Vec<Word> {
    let known = |busy: &Option<u8>| match busy {
        Some(_) => Word::Ok,
        None => Word::Unknown,
    };
    let mut words: Vec<_> = node.busy.iter().map(known).collect();
    let mut others = Vec::new();
    for thread in &node.threads {
        let known = match thread.role {
            Role::Worker(number) => words.get_mut(usize::from(number)),
            Role::Timer => None,
        };
        match known {
            Some(word) => *word = word_of_thread(thread),
            None => others.push(word_of_thread(thread)),
        }
    }
    others.extend(words);
    others
}

impl Page<'_> {
    pub fn overview(&self, area: Rect, buf: &mut Buffer) {
        let (verdict, rest) = split(area, 4);
        self.verdict(verdict, buf);
        self.everybody(row(verdict, 3), buf);
        if area.width >= 120 && area.height >= 30 {
            return self.wide(split(rest, 1).1, buf);
        }
        let (mut rest, problems) = (rest, self.app.problems().len());
        // Who looks at one machine wants to know what to do about it.
        let is_machine = matches!(self.app.place, Place::Node(_));
        let has_room = area.height >= if is_machine { 20 } else { 26 };
        let advice = match has_room {
            true => self.advice(area.width).len().min(2),
            false => 0,
        };
        let list = 1 + problems.clamp(1, 3) as u16 + advice as u16;
        let members = 6.min(1 + self.app.members().len() as u16);
        // The lists come first: the charts take what is left.
        let height = rest.height.saturating_sub(list + members);
        if area.width >= 76 && height >= 5 {
            let (charts, below) = split(rest, height.min(rest.height / 3 + 1).max(5));
            let (a, b) = beside(charts, charts.width / 2 - 1);
            self.rate_chart(a, buf);
            self.latency_chart(b, buf);
            rest = below;
        } else if height >= 12 {
            let each = (height / 2).min(8);
            let (a, below) = split(rest, each);
            let (b, below) = split(below, each);
            self.rate_chart(a, buf);
            self.latency_chart(b, buf);
            rest = below;
        }
        let (list, rest) = split(rest, list);
        self.problem_list(list, buf);
        self.member_list(rest, buf);
    }

    fn wide(&self, area: Rect, buf: &mut Buffer) {
        let log = (area.height / 5).clamp(6, 12);
        let (main, log) = split(area, area.height - log);
        let (charts, lists) = beside(main, area.width * 2 / 5);
        let each = charts.height / 3;
        let (a, rest) = split(charts, each);
        let (b, c) = split(rest, each);
        self.rate_chart(a, buf);
        self.latency_chart(b, buf);
        self.failure_chart(c, buf);
        let advice = self.advice(lists.width).len();
        let problems = self.app.problems().len().max(1) + advice;
        let problems = (problems as u16 + 1).min(lists.height / 3);
        let (list, rest) = split(lists, problems + 1);
        self.problem_list(split(list, problems).0, buf);
        self.member_list(rest, buf);
        self.latest_lines(log, buf);
    }

    /// One sign for each agent or thread, always in the same place.
    fn everybody(&self, area: Rect, buf: &mut Buffer) {
        let (app, look) = (self.app, self.look);
        let Some(moment) = app.moment().filter(|_| area.height > 0) else {
            return;
        };
        // Then they have no figures any more, and are done or not.
        let is_over = matches!(moment.now.phase, Phase::Draining | Phase::Finished);
        let (what, words) = match &app.place {
            Place::Test if is_over => {
                let nodes = moment.now.nodes.iter().zip(&moment.words);
                let words = nodes.map(|(node, word)| match node.state {
                    State::Finished if !word.is_trouble() => Word::Ok,
                    _ => *word,
                });
                ("Agents", words.collect())
            }
            Place::Test => ("Agents", moment.words.clone()),
            Place::Node(_) if is_over => ("Threads", Vec::new()),
            Place::Node(name) => {
                let node = moment.now.node(name);
                ("Threads", node.map_or(Vec::new(), words_of_threads))
            }
            Place::Thread(..) => return,
        };
        if words.is_empty() || app.is_stale() {
            let line = format!(" {what:<8} ?");
            return Span::styled(line, look.bold()).render(area, buf);
        }
        let count = |word: Word| words.iter().filter(|w| **w == word).count();
        let ok = count(Word::Ok);
        let style = match ok == words.len() {
            true => look.good(),
            false => look.bold(),
        };
        let mut line = vec![
            Span::styled(format!(" {what:<8}"), look.bold()),
            Span::styled(format!(" {:<7}", format!("{ok}/{}", words.len())), style),
        ];
        let room = usize::from(area.width).saturating_sub(40).clamp(8, 100);
        for group in words.chunks(words.len().div_ceil(room).max(1)) {
            let word = *group.iter().min().expect("chunks are not empty");
            let sign = match word {
                Word::Ok => "■",
                Word::Unknown => "·",
                _ => "!",
            };
            let style = match word.is_trouble() {
                true => look.badge(look.trouble(word)),
                false => look.trouble(word),
            };
            line.push(Span::styled(sign, style));
        }
        let troubles = [
            Word::Lost,
            Word::Silent,
            Word::Stuck,
            Word::Fails,
            Word::Slow,
            Word::Late,
            Word::Waits,
            Word::Low,
        ];
        let mut between = "  ";
        if is_over {
            line.push(Span::raw("  done"));
            between = ", ";
        }
        for word in troubles.into_iter().filter(|word| count(*word) > 0) {
            let name = match (word, count(word)) {
                (Word::Fails, 2..) => "fail".into(),
                (Word::Waits, 2..) => "wait".into(),
                _ => word.text().to_lowercase(),
            };
            let text = format!("{between}{} {name}", count(word));
            line.push(Span::styled(text, look.trouble(word)));
            between = ", ";
        }
        clip(Line::from(line), area.width).render(area, buf);
    }

    // --- The three answers ----------------------------------------------------------

    fn verdict(&self, area: Rect, buf: &mut Buffer) {
        let look = self.look;
        let answers = [
            ("Load", self.load()),
            ("Target", self.target()),
            ("Client", self.client()),
        ];
        for (y, (what, (mut word, mut text))) in answers.into_iter().enumerate() {
            if let Some(ago) = self.ago() {
                text = match word.is_trouble() {
                    true => format!("{ago}: {}, {text}", word.text()),
                    false => format!("{ago}: {text}"),
                };
                word = Word::Unknown;
            }
            let what = Span::styled(format!(" {what:<8}"), look.bold());
            let here = row(area, y as u16);
            Line::from(vec![what, look.word(word)]).render(here, buf);
            let rest = from(here, 17);
            let width = rest.width.saturating_sub(1);
            clip(Line::from(text), width).render(rest, buf);
        }
    }

    /// Why there are no figures.
    fn not_known(&self) -> (Word, String) {
        let app = self.app;
        let node = app.place.node().and_then(|name| app.now()?.node(name));
        let state = node.map(|node| node.state);
        let is_paused = app.now().is_some_and(|now| now.held == Some(0.0));
        let phase = app.now().map(|now| now.phase);
        // Delays and latencies are those of requests that are done.
        let is_quiet = app.figures().filter(|f| f.done == Some(0.0));
        let sent = is_quiet.and_then(|f| f.sent);
        let nodes = app.now().map_or(&[][..], |now| &now.nodes);
        let nodes = nodes.iter().filter(|_| app.place == Place::Test);
        let have_told = nodes.clone().filter(|n| n.figures.done.is_some());
        let text = match (state, phase) {
            (Some(State::Silent | State::Lost), _) => "not known while the agent does not answer",
            (Some(State::Failed), _) => "it does not take part any more",
            (_, Some(Phase::Draining | Phase::Finished)) => "nothing is sent any more",
            _ if is_paused => "not known while nothing is sent",
            (_, None) => "the test has not started yet",
            _ if sent == Some(0.0) => "nothing was sent in the last interval",
            _ if sent.is_some() => "nothing was answered in the last interval",
            _ if have_told.clone().count() > 0 => {
                let (told, all) = (have_told.count(), nodes.count());
                return (
                    Word::Unknown,
                    format!("known of only {told} of {all} agents"),
                );
            }
            _ if nodes.clone().any(|n| n.state == State::Silent) => "no news of any agent",
            _ => "no figures yet",
        };
        (Word::Unknown, text.into())
    }

    /// The first of these problems that is about a side, and how many more there are.
    fn first_of(&self, side: Side) -> Option<(&Problem, usize)> {
        let problems = self.app.problems().into_iter();
        let mut problems = problems.filter(|p| p.topic.side == side && p.word().is_trouble());
        let first = problems.next()?;
        Some((first, problems.count()))
    }

    fn told(&self, problem: &Problem) -> String {
        match *problem.place() == self.app.place {
            true => problem.text.clone(),
            false => format!("{}: {}", path(self.app, problem.place()), problem.text),
        }
    }

    fn load(&self) -> (Word, String) {
        let app = self.app;
        let (Some(now), Some(f)) = (app.now(), app.figures()) else {
            return self.not_known();
        };
        let is_part = matches!(app.place, Place::Node(_)) && !app.is_top();
        if now.phase == Phase::Preparing {
            let ready = |node: &&Node| node.state != State::Preparing;
            let ready = now.nodes.iter().filter(ready).count();
            let text = match app.model.about.on_agents {
                true => format!("{ready} of {} agents are ready", now.nodes.len()),
                false => "the test is starting".into(),
            };
            return (Word::Unknown, text);
        }
        if now.phase == Phase::Draining {
            let text = "nothing is sent any more, it waits for the last answers";
            return (Word::Unknown, text.into());
        }
        if now.phase == Phase::Finished {
            let outcome = app.outcome.as_deref().unwrap_or("the test is over");
            return (Word::Unknown, outcome.into());
        }
        let width = |n| fmt::rate(n, 11);
        let Some(sent) = f.sent else {
            let (word, mut text) = self.not_known();
            let interval = app.model.about.interval;
            let interval = interval.filter(|interval| now.interval == 0.0 && now.at < *interval);
            if let Some(interval) = interval {
                text += &format!(", the first come after {}", seconds(interval));
            }
            return (word, text);
        };
        let Some(asked) = f.asked else {
            let text = format!("{} requests/s, of an unknown number", width(sent));
            return (Word::Unknown, text);
        };
        if now.held == Some(0.0) && asked <= 0.0 {
            if sent <= 0.0 {
                return (Word::Ok, "paused by hand: nothing is sent".into());
            }
            if !catches_up(&app.model.about, app.back_from_here(), &app.place) {
                // They can be from just before the pause.
                return (Word::Ok, "paused by hand".into());
            }
            // Those that wait for a connection still get one.
            let text = "that had to wait are still sent";
            let text = format!("paused by hand, but {}/s {text}", width(sent));
            return (Word::Late, text);
        }
        let about = &app.model.about;
        let unsent = self.may_be_unsent();
        let at_most = unsent.map_or("", |_| "at most ");
        let mut text = format!("{at_most}{} of {} requests/s", width(sent), width(asked));
        if is_part {
            text += ", its share";
        }
        let what_is_sent = text.clone();
        let is_silent = |node: &&Node| node.state == State::Silent && !is_part;
        let silent: Vec<_> = now.nodes.iter().filter(is_silent).collect();
        let mut word = if is_low(about, app.back_from_here(), &app.place) {
            text += &format!(", {}", fmt::known(f.achieved(), fmt::part));
            Word::Low
        } else if let Some(why) = unsent {
            text += &format!(", {why}");
            Word::Unknown
        } else if catches_up(about, app.back_from_here(), &app.place) {
            text += ", to make up for lost time";
            Word::Late
        } else {
            Word::Ok
        };
        if !silent.is_empty() {
            text += &match silent[..] {
                [only] => format!(", and no news of {}", only.name),
                _ => format!(", and no news of {} agents", silent.len()),
            };
            // The others can do what they should.
            if word == Word::Ok {
                word = Word::Unknown;
            }
        }
        // Nobody else is to blame for these.
        let waits = self.first_of(Side::Load).map(|(problem, _)| problem);
        if let Some(problem) = waits.filter(|p| p.word() != Word::Low) {
            word = problem.word();
            let waiting = f.waiting.filter(|_| waits_for_connections(f));
            // That says why it is less, and there is no room for both.
            text = match waiting.filter(|_| word == Word::Waits) {
                Some(waiting) => {
                    let what = awaited(needs_of(about, f));
                    let waiting = fmt::count(waiting as f64);
                    format!("{what_is_sent}, {waiting} wait for a {what}")
                }
                None => format!("{what_is_sent}, {}", self.told(problem)),
            };
        }
        let control = now.control.as_ref().filter(|_| app.is_top());
        if now.held.is_some() {
            text += ". Held by hand";
        } else if let Some(reason) = control.and_then(|control| control.held_back_by.as_ref()) {
            text += &format!(". Held back by {reason}");
        } else if let Some((now, before)) = control.map(|c| c.wants).zip(app.wanted_before()) {
            // What the controller will do is not known, only what it has done.
            let is_adaptive = control.is_some_and(|c| c.kind == ControllerType::Arbiter);
            if is_adaptive && now > 1.001 * before {
                text += ", and rising";
            }
        }
        (word, text)
    }

    /// Why nobody knows how many of the requests were sent, if that is so.
    fn may_be_unsent(&self) -> Option<&'static str> {
        let app = self.app;
        let is_slow = app.problems().iter().any(|p| p.word() == Word::Slow);
        may_be_unsent(&app.model.about, app.back_from_here(), &app.place, is_slow)
    }

    fn target(&self) -> (Word, String) {
        let app = self.app;
        if let Some((problem, more)) = self.first_of(Side::Target) {
            let has_others = app.now().is_some_and(|now| now.nodes.len() > 1);
            let only = match problem.place() {
                Place::Node(_) if app.place == Place::Test && more == 0 && has_others => "only ",
                _ => "",
            };
            let more = match more {
                0 => String::new(),
                more => format!("  (+{more} more)"),
            };
            return (
                problem.word(),
                format!("{only}{}{more}", self.told(problem)),
            );
        }
        let (Some(now), Some(f)) = (app.now(), app.figures()) else {
            return self.not_known();
        };
        let (Some(done), Some(failed)) = (f.done, f.failed_by_target()) else {
            return self.not_known();
        };
        let fails = match failed > 0.0 {
            true => format!("{} fail", fmt::part(failed)),
            false => "none fail".into(),
        };
        if app.model.about.no_answers {
            let text = "the test does not wait for answers";
            return (
                Word::Unknown,
                match failed > 0.0 {
                    true => format!("{text}, and {fails}"),
                    false => text.into(),
                },
            );
        }
        let gets = f.sent.filter(|_| f.waiting > Some(0)).map(|sent| {
            // The others still wait, so it gets less than it should.
            let at_most = self.may_be_unsent().map_or("", |_| "at most ");
            format!("gets {at_most}{}/s, ", fmt::rate(sent, 11))
        });
        let mut text = gets.unwrap_or_default();
        let part = of_target(f);
        // Whether that is the target or the way there.
        if let Some(p99) = f.service.p99.map(|p99| fmt::ms(Some(p99))) {
            text += &match self.p99_of_the_others(now) {
                Some(others) => format!("p99 is {p99} ms {part} (the others: {others}), "),
                None => format!("p99 is {p99} ms {part}, "),
            };
        }
        text += &fails;
        if f.sent.is_some_and(|sent| done < 0.95 * sent) {
            text += &format!(", it answers {}/s", fmt::rate(done, 11));
        }
        // Whether it copes with those that wait, too, is not known.
        let is_low = || is_low(&app.model.about, app.back_from_here(), &app.place);
        match waits_for_connections(f) && is_low() {
            true => (Word::Unknown, text),
            false => (Word::Ok, text),
        }
    }

    /// At the target, for one agent of several.
    fn p99_of_the_others(&self, now: &Snapshot) -> Option<String> {
        let Place::Node(name) = &self.app.place else {
            return None;
        };
        let others = now.nodes.iter().filter(|node| node.name != *name);
        let others = median(others.filter_map(|node| node.figures.service.p99))?;
        Some(fmt::ms(Some(others)))
    }

    fn client(&self) -> (Word, String) {
        if let Some((problem, more)) = self.first_of(Side::Client) {
            let more = match more {
                0 => String::new(),
                more => format!("  (+{more} more)"),
            };
            return (problem.word(), format!("{}{more}", self.told(problem)));
        }
        let figures = self.app.figures();
        let Some(late) = figures.and_then(|f| f.late) else {
            return self.not_known();
        };
        let text = match late > 0.0 {
            true => format!(
                "{} of the requests start more than 1 ms late",
                fmt::part(late)
            ),
            false => "all requests start on time".into(),
        };
        (Word::Ok, text)
    }

    // --- Charts ---------------------------------------------------------------------

    pub fn rate_chart(&self, area: Rect, buf: &mut Buffer) {
        let place = &self.app.place;
        let series = self.series(area.width, |moment| {
            let f = moment.figures(place)?;
            let done = f.done?;
            Some(Bar::new(done, f.asked.unwrap_or(done)))
        });
        let chart = Chart::new(series, self.look.good());
        self.chart(
            area,
            buf,
            "Rate/s",
            Some(Legend::new("done", "not done")),
            chart,
        );
    }

    fn latency_chart(&self, area: Rect, buf: &mut Buffer) {
        let (chart, parts) = self.latencies(area.width, |quantiles| quantiles.p99);
        self.chart(area, buf, "p99, ms", Some(parts), chart);
    }

    fn failure_chart(&self, area: Rect, buf: &mut Buffer) {
        let place = &self.app.place;
        let series = self.series(area.width, |moment| {
            let f = moment.figures(place)?;
            let failed = Kind::ALL.map(|kind| f.failed(kind).map(|failed| failed.per_sec));
            let sum = failed.into_iter().sum::<Option<f64>>()?;
            Some(Bar::new(sum, sum))
        });
        let chart = Chart::new(series, self.look.bad());
        self.chart(area, buf, "Failed or not sent, per second", None, chart);
    }

    // --- Lists ----------------------------------------------------------------------

    /// What helps against the chosen problem, or against the first one.
    fn advice(&self, width: u16) -> Vec<String> {
        let problems = self.app.problems();
        let chosen = match self.app.current() {
            Some(Item::Problem(topic)) => problems.iter().find(|p| p.topic == topic),
            _ => problems.first(),
        };
        let width = usize::from(width.saturating_sub(11));
        chosen.map_or(Vec::new(), |problem| wrap(&problem.advice, width))
    }

    fn problem_list(&self, area: Rect, buf: &mut Buffer) {
        let (app, look) = (self.app, self.look);
        if area.height < 2 {
            return;
        }
        let problems = app.problems();
        let count = match problems.iter().filter(|p| p.word().is_trouble()).count() {
            0 => Vec::new(),
            n => vec![Span::styled(format!(" {n}"), look.warn())],
        };
        let since = if problems.is_empty() { "" } else { "since" };
        let title = self.dated("Problems");
        heading(look, row(area, 0), buf, &title, count, since);
        let (_, body) = split(area, 1);
        if problems.is_empty() {
            let is_known = app.now().is_some_and(|now| now.figures.done.is_some());
            let text = if is_known { "   none" } else { "   –" };
            Span::styled(text, look.dim()).render(row(body, 0), buf);
            return;
        }
        let current = match app.current() {
            Some(Item::Problem(topic)) => Some(topic),
            _ => None,
        };
        let at = problems
            .iter()
            .position(|p| Some(&p.topic) == current.as_ref());
        let height = problems.len().min(body.height.into());
        let room = usize::from(body.height) - height;
        let advice = self.advice(area.width);
        for (y, text) in advice.iter().take(room).enumerate() {
            let text = match y + 1 == room && advice.len() > room {
                true => format!("         {text} …"),
                false => format!("         {text}"),
            };
            let here = row(body, (height + y) as u16);
            clip(Line::from(Span::styled(text, look.dim())), here.width).render(here, buf);
        }
        let offset = (at.unwrap_or(0) + 1).saturating_sub(height);
        let names = problems.iter().map(|p| width_of(&path(app, p.place())));
        let names = names.max().unwrap_or(0).min(26);
        let shown = problems.iter().enumerate().skip(offset).take(height);
        for (y, (i, problem)) in shown.enumerate() {
            let here = row(body, y as u16);
            let is_chosen = at == Some(i);
            let since = fmt::clock(problem.since);
            let word = look.word(problem.word());
            let gap = " ".repeat(8 - word.width().min(7));
            let name = pad(&path(app, problem.place()), names);
            let line = Line::from(vec![
                Span::raw(if is_chosen { "▶ " } else { "  " }),
                word,
                Span::raw(gap),
                Span::styled(name, look.bold()),
                Span::raw(format!("  {}", problem.text)),
            ]);
            let end = since.len() as u16 + 1;
            clip(line, here.width.saturating_sub(end + 1)).render(here, buf);
            Span::raw(since).render(from(here, here.width.saturating_sub(end)), buf);
            if is_chosen {
                mark(here, buf);
            }
        }
        let list = split(body, height as u16).0;
        self.scrollbar(list, buf, problems.len(), offset);
    }

    /// The end of the log.
    pub fn latest_lines(&self, area: Rect, buf: &mut Buffer) {
        let (app, look) = (self.app, self.look);
        heading(look, row(area, 0), buf, "Log", Vec::new(), "l opens it");
        let body = split(area, 1).1;
        let until = app.until();
        // A few hundred are enough for the last rows, also if many are the same.
        let lines = app.model.log.iter().rev().filter(|line| {
            line.level <= Level::Info
                && until.is_none_or(|until| line.at < until)
                && app.is_about_here(line)
        });
        let lines: Vec<_> = lines.take(300).collect();
        let rows = crate::app::fold(lines.into_iter().rev(), &app.model.names());
        let skip = rows.len().saturating_sub(body.height.into());
        for (y, one) in rows.iter().skip(skip).enumerate() {
            let here = row(body, y as u16);
            self.line(one, "", here.width).render(here, buf);
        }
    }
}
