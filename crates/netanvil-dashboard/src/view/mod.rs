//! Everything that is drawn. The frame around the screens is here, each screen has a
//! file of its own.

mod chart;
mod control;
mod failures;
mod latency;
mod log;
mod members;
mod overview;
mod parts;
mod popup;
mod thread;

use std::cell::Cell;

use netanvil_proto::log::Level;
use netanvil_proto::watch::{Phase, Secs, Snapshot};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

use crate::app::{App, Screen};
use crate::findings::{seconds, Problem, Word};
use crate::fmt;
use crate::model::Place;
use parts::*;

/// What the terminal can show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Look {
    /// Colour repeats what words and signs say, so it can be left out.
    pub colour: bool,
    /// Otherwise there are only the signs of ASCII.
    pub unicode: bool,
}

impl Default for Look {
    fn default() -> Self {
        Self {
            colour: true,
            unicode: true,
        }
    }
}

impl Look {
    /// What the environment says about the terminal.
    pub fn detect() -> Self {
        Self::of(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
    }

    fn of(variable: impl Fn(&str) -> Option<String>) -> Self {
        let locale = ["LC_ALL", "LC_CTYPE", "LANG"];
        let locale = locale.into_iter().find_map(&variable).unwrap_or_default();
        let locale = locale.to_lowercase();
        // The font of the Linux console has too few signs.
        let is_console = variable("TERM").is_some_and(|term| term == "linux");
        Self {
            colour: variable("NO_COLOR").is_none(),
            unicode: ["utf-8", "utf8"].iter().any(|name| locale.contains(name)) && !is_console,
        }
    }

    fn fg(self, colour: Color) -> Style {
        match self.colour {
            true => Style::new().fg(colour),
            false => Style::new(),
        }
    }

    fn dim(self) -> Style {
        Style::new().add_modifier(Modifier::DIM)
    }

    fn bold(self) -> Style {
        Style::new().add_modifier(Modifier::BOLD)
    }

    fn good(self) -> Style {
        self.fg(Color::Green)
    }

    /// For a sign or a word. Sentences and numbers that warn are bold, without a
    /// colour, because yellow is hard to read on a light background.
    fn warn(self) -> Style {
        self.fg_or_bold(Color::Yellow)
    }

    fn bad(self) -> Style {
        self.fg(Color::Red).add_modifier(Modifier::BOLD)
    }

    fn key(self) -> Style {
        self.fg_or_bold(Color::Cyan)
    }

    /// Never both: many terminals show a brighter colour if it is bold, and nobody can
    /// read that on a light background.
    fn fg_or_bold(self, colour: Color) -> Style {
        match self.colour {
            true => Style::new().fg(colour),
            false => self.bold(),
        }
    }

    /// The sign or word on a ground of its colour.
    fn badge(self, style: Style) -> Style {
        match style.fg {
            // These can be as light as the background, which would be the text.
            Some(colour @ (Color::Yellow | Color::Cyan)) => {
                Style::new().fg(Color::Black).bg(colour)
            }
            _ => style.add_modifier(Modifier::REVERSED),
        }
    }

    /// What the target needs, and what a thread works.
    fn solid(self) -> Style {
        self.fg(Color::Cyan)
    }

    /// What should not be there.
    fn gap(self) -> Style {
        self.fg(Color::Yellow)
    }

    /// The wait for a connection, for which nobody knows who is to blame.
    fn waits(self) -> Style {
        self.fg(Color::Magenta)
    }

    fn trouble(self, word: Word) -> Style {
        match word {
            Word::Ok => self.good(),
            Word::Unknown | Word::Note => self.dim(),
            Word::Late | Word::Waits | Word::Low => self.warn(),
            _ => self.bad(),
        }
    }

    fn word(self, word: Word) -> Span<'static> {
        let style = self.trouble(word);
        match word.is_trouble() {
            true => Span::styled(format!(" {} ", word.text()), self.badge(style)),
            false => Span::styled(format!(" {}", word.text()), style),
        }
    }

    fn level(self, level: Level) -> Style {
        match level {
            Level::Error => self.bad(),
            Level::Warn => self.warn(),
            Level::Info => Style::new(),
            Level::Debug | Level::Trace => self.dim(),
        }
    }
}

struct Page<'a> {
    app: &'a App,
    look: Look,
    /// Rows of the longest list, for PgUp and PgDn.
    rows: Cell<usize>,
}

/// Below this size there is one line.
const LEAST: (u16, u16) = (40, 8);

pub fn draw(app: &mut App, look: Look, area: Rect, buf: &mut Buffer) {
    let page = Page {
        app,
        look,
        rows: Cell::new(1),
    };
    if area.width < LEAST.0 || area.height < LEAST.1 {
        page.one_line(area, buf);
    } else {
        page.frame(area, buf);
    }
    app.page = page.rows.get();
    if !look.unicode {
        without_unicode(buf);
    }
}

/// Put signs of ASCII in the place of all others.
fn without_unicode(buf: &mut Buffer) {
    for cell in &mut buf.content {
        let sign = match cell.symbol() {
            symbol if symbol.is_ascii() => continue,
            "█" | "▇" | "▆" | "▅" | "▄" | "■" | "┃" => '#',
            "▃" | "▂" | "▁" | "·" | "┄" | "…" => '.',
            "░" => ':',
            "▒" => '%',
            "─" | "╌" | "–" => '-',
            "━" => '=',
            "┤" | "│" | "▏" => '|',
            "╭" | "╮" | "╰" | "╯" => '+',
            "▶" | "►" | "›" | "→" => '>',
            "←" => '<',
            "↑" | "▲" => '^',
            "↓" | "▼" => 'v',
            "×" => 'x',
            _ => '?',
        };
        cell.set_char(sign);
    }
}

impl Page<'_> {
    fn frame(&self, area: Rect, buf: &mut Buffer) {
        let (app, look) = (self.app, self.look);
        self.title(row(area, 0), buf);
        let mut y = 1;
        if area.height >= 14 {
            self.time(row(area, y), buf);
            y += 1;
        }
        self.tabs(row(area, y), buf);
        y += 1;
        let content = Rect {
            y: area.y + y,
            height: area.height - y - 1,
            ..area
        };
        match app.screen {
            Screen::Overview if app.place.thread().is_some() => self.thread(content, buf),
            Screen::Overview => self.overview(content, buf),
            Screen::Members => self.member_list(content, buf),
            Screen::Latency => self.latency(content, buf),
            Screen::Failures => self.failures(content, buf),
            Screen::Control => self.control(content, buf),
            Screen::Log => self.log(content, buf),
        }
        let last = row(area, area.height - 1);
        match app.notice() {
            Some(notice) => {
                let notice = Span::styled(format!(" {notice}"), look.bold());
                clip(Line::from(notice), last.width).render(last, buf);
            }
            None => self.keys(last, buf),
        }
        if let Some(question) = &app.question {
            popup::question(app, look, question, area, buf);
        }
        if app.help {
            popup::help(app, look, area, buf);
        }
    }

    /// Where this is, and how the test is going.
    fn title(&self, area: Rect, buf: &mut Buffer) {
        let (app, look) = (self.app, self.look);
        let mut parts = vec![app.model.about.name.clone()];
        if let Some(node) = app.place.node().filter(|_| app.model.about.on_agents) {
            parts.push(node.into());
        }
        parts.extend(app.place.thread().map(|role| role.to_string()));
        let last = parts.len() - 1;
        let mut path = vec![Span::raw(" ")];
        for (i, part) in parts.into_iter().enumerate() {
            if i > 0 {
                path.push(Span::styled(" › ", look.dim()));
            }
            path.push(match i == last {
                true => Span::styled(part, look.bold()),
                false => Span::raw(part),
            });
        }
        if app.is_top() {
            let what = format!("  {}", app.model.about.what);
            path.push(Span::styled(what, look.dim()));
        }
        let right = self.state(area.width >= 70);
        let width = (right.width() as u16).min(area.width);
        let left = Rect {
            width: area.width.saturating_sub(width + 1),
            ..area
        };
        clip(Line::from(path), left.width).render(left, buf);
        right.render(from(area, area.width - width), buf);
    }

    fn state(&self, with_age: bool) -> Line<'static> {
        let (app, look) = (self.app, self.look);
        let Some(now) = app.now() else {
            let text = Span::styled(" STARTING ", look.badge(look.warn()));
            return Line::from(text);
        };
        if app.back.is_some() {
            let ago = app.latest().map_or(0.0, |latest| latest.at - now.at);
            let (at, ago) = (fmt::clock(now.at), fmt::clock(ago));
            let text = match with_age {
                true => format!(" LOOKING BACK at {at}, {ago} ago "),
                false => format!(" BACK at {at} "),
            };
            return Line::from(Span::styled(text, look.badge(look.key())));
        }
        let about = &app.model.about;
        let goes_on = now.phase != Phase::Finished && now.phase != Phase::Preparing;
        // It goes on between two snapshots.
        let time = app.model.time(app.clock);
        let time = time.filter(|_| goes_on && !app.is_stale());
        let time = time.unwrap_or(now.at).max(0.0);
        let (text, style) = self.state_in_words(now, time);
        let mut line = vec![Span::styled(format!(" {text} "), style)];
        let time = fmt::clock(time);
        line.push(Span::raw(match about.planned {
            Some(planned) => format!(" {time} of {} ", fmt::clock(planned)),
            None => format!(" {time} "),
        }));
        let has_figures = goes_on && now.interval > 0.0;
        if let Some(age) = app.model.age(app.clock).filter(|_| with_age && has_figures) {
            let text = match age {
                age if age < 100.0 => format!(" {age:.0} s old "),
                age => format!(" {} old ", fmt::clock(age)),
            };
            let style = match app.is_stale() {
                true => look.warn(),
                false => look.dim(),
            };
            line.push(Span::styled(text, style));
        }
        Line::from(line)
    }

    fn state_in_words(&self, now: &Snapshot, time: Secs) -> (String, Style) {
        let look = self.look;
        let (warn, warmup) = (look.warn(), self.app.model.about.warmup);
        match (now.phase, now.held) {
            _ if self.app.is_stale() => ("NO NEWS".into(), look.badge(warn)),
            (Phase::Preparing, _) => ("STARTING".into(), warn),
            (Phase::Draining, _) => ("STOPPING".into(), look.badge(warn)),
            (Phase::Finished, _) => ("OVER".into(), look.badge(look.bold())),
            (_, Some(0.0)) => ("PAUSED".into(), look.badge(warn)),
            (_, Some(rate)) => {
                let text = format!("HELD at {}/s", fmt::chosen_rate(rate, 11));
                (text, look.badge(warn))
            }
            (Phase::Warmup, _) if warmup.is_none_or(|warmup| time < warmup) => {
                ("WARM-UP".into(), warn)
            }
            (Phase::Warmup | Phase::Running, _) => ("RUNNING".into(), look.good()),
        }
    }

    /// The test from its start to its end: where all was well, and where not.
    fn time(&self, area: Rect, buf: &mut Buffer) {
        let (app, look) = (self.app, self.look);
        let area = Rect {
            x: area.x + 1,
            width: area.width - 2,
            ..area
        };
        let history = &app.model.history;
        let last = history.back().map_or(0.0, |moment| moment.now.at);
        let planned = app.model.about.planned.unwrap_or(last);
        let per_column = planned.max(last).max(1.0) / f64::from(area.width);
        let columns = usize::from(area.width);
        let column = |at: f64| ((at / per_column) as usize).min(columns - 1);
        let mut worst: Vec<Option<Word>> = vec![None; columns];
        for moment in history.iter() {
            // An interval can be longer than a column.
            let begin = column((moment.now.at - moment.now.interval).max(0.0));
            let word = self.worst(moment);
            for cell in &mut worst[begin..=column(moment.now.at)] {
                *cell = Some(cell.map_or(word, |before| before.min(word)));
            }
        }
        for (x, word) in worst.into_iter().enumerate() {
            let cell = &mut buf[(area.x + x as u16, area.y)];
            match word {
                None => cell.set_char('┄').set_style(look.dim()),
                Some(Word::Unknown) => cell.set_char('━').set_style(look.dim()),
                Some(word) if word.is_trouble() => cell.set_char('▄').set_style(look.trouble(word)),
                Some(_) => cell.set_char('━').set_style(look.good()),
            };
        }
        if let (Some(_), Some(now)) = (app.back, app.now()) {
            let style = look.badge(look.key());
            let cell = &mut buf[(area.x + column(now.at) as u16, area.y)];
            cell.set_char('▼').set_style(style);
        }
    }

    /// How something is now. If the figures are too old, nobody knows that it is fine.
    fn now(&self, word: Word) -> Word {
        match word {
            Word::Ok if self.app.is_stale() => Word::Unknown,
            word => word,
        }
    }

    /// `13 s ago`, if the figures are too old.
    fn ago(&self) -> Option<String> {
        let age = self.app.model.age(self.app.clock)?;
        self.app.is_stale().then(|| format!("{} ago", seconds(age)))
    }

    /// The heading of something that may have changed since then.
    fn dated(&self, heading: &str) -> String {
        match self.ago() {
            Some(ago) => format!("{heading} {ago}"),
            None => heading.into(),
        }
    }

    /// The worst that this moment has to say about the place that is shown.
    fn worst(&self, moment: &crate::model::Moment) -> Word {
        let place = &self.app.place;
        if place.thread().is_some() {
            return moment.word(place);
        }
        let here = moment.problems.iter().filter(|p| place.contains(p.place()));
        let word = here.map(Problem::word).find(|word| word.is_trouble());
        word.unwrap_or(match moment.now.phase {
            Phase::Warmup | Phase::Running => Word::Ok,
            _ => Word::Unknown,
        })
    }

    fn tabs(&self, area: Rect, buf: &mut Buffer) {
        let (app, look) = (self.app, self.look);
        let problems = app.model.log.iter();
        let problems = problems.filter(|l| l.level <= Level::Warn && app.is_about_here(l));
        let problems = problems.count();
        let is_short = area.width < 70;
        let is_shortest = area.width < 50;
        let mut x = area.x + 1;
        for (i, screen) in Screen::ALL.into_iter().enumerate() {
            if !app.has(screen) {
                continue;
            }
            let title = match screen {
                Screen::Overview => "Overview",
                Screen::Members if app.place == Place::Test => "Agents",
                Screen::Members => "Threads",
                Screen::Latency => "Latency",
                Screen::Failures => "Failures",
                Screen::Control => "Control",
                Screen::Log => "Log",
            };
            let is_here = screen == app.screen;
            let is_short = is_short && !is_here;
            let title = match is_short {
                true => &title[..3],
                false if is_shortest => &title[..title.len().min(5)],
                false => title,
            };
            let gap = if is_short { "" } else { " " };
            let here = look.badge(look.bold());
            let (key, style) = match is_here {
                true => (here, here),
                false => (look.key(), Style::new()),
            };
            let mut text = vec![
                Span::styled(format!("{gap}{}{gap}", i + 1), key),
                Span::styled(format!("{title}{gap}"), style),
            ];
            if screen == Screen::Log && problems > 0 {
                text.push(Span::styled(format!("{problems}!"), look.warn()));
            }
            let line = Line::from(text);
            let width = line.width() as u16;
            if x + width > area.right() {
                break;
            }
            line.render(Rect { x, width, ..area }, buf);
            x += width + 1;
        }
    }

    /// The keys that are of use here, as many as there is room for.
    fn keys(&self, area: Rect, buf: &mut Buffer) {
        let (app, look) = (self.app, self.look);
        if app.typing {
            let line = Line::from(vec![
                Span::styled(" / ", look.key()),
                Span::styled(format!("{}▏", self.typed_filter()), look.bold()),
                Span::styled("   all words must be there, !word must not   ", look.dim()),
                Span::styled("Enter", look.key()),
                Span::raw(" keep  "),
                Span::styled("Esc", look.key()),
                Span::raw(" clear"),
            ]);
            clip(line, area.width).render(area, buf);
            return;
        }
        let last = [("?", "help"), ("q", "leave")];
        let width = |key: &(&str, &str)| (width_of(key.0) + width_of(key.1) + 3) as u16;
        let reserved = 1 + last.iter().map(width).sum::<u16>();
        let mut left = area.width.saturating_sub(reserved);
        if let Some(silence) = &app.silence {
            let silence = Span::styled(format!(" {silence}"), look.bold());
            clip(Line::from(silence), left).render(area, buf);
            let last = last.iter().flat_map(|(key, what)| {
                let key = Span::styled(*key, look.key());
                [key, Span::raw(format!(" {what}  "))]
            });
            Line::from(last.collect::<Vec<_>>()).render(from(area, left + 1), buf);
            return;
        }
        let mut line = vec![Span::raw(" ")];
        let keys = self.useful_keys();
        let shown = keys.iter().take_while(|key| {
            let fits = width(key) <= left;
            left = left.saturating_sub(width(key));
            fits
        });
        for (key, what) in shown.chain(&last) {
            line.push(Span::styled(key.to_string(), look.key()));
            line.push(Span::raw(format!(" {what}  ")));
        }
        clip(Line::from(line), area.width).render(area, buf);
    }

    fn useful_keys(&self) -> Vec<(&'static str, &'static str)> {
        let app = self.app;
        let phase = app.latest().map_or(Phase::Preparing, |now| now.phase);
        let mut keys = Vec::new();
        if app.back.is_some() {
            keys.extend([("←→", "earlier, later"), ("Space", "back to now")]);
        } else if phase == Phase::Finished {
            keys.push(("←", "look back"));
        }
        if app.screen == Screen::Failures {
            keys.push(("↑↓", "choose"));
        } else if !app.items().is_empty() {
            keys.extend([("↑↓", "choose"), ("Enter", "open")]);
        }
        if !app.is_top() || app.screen != Screen::Overview {
            keys.push(("Esc", "back"));
        }
        if app.screen == Screen::Log {
            let fold = if app.unfolded { "fold" } else { "unfold" };
            keys.extend([("/", "search"), ("e w i d", "level"), ("f", fold)]);
        } else {
            keys.push(("l", "log"));
        }
        if !app.is_top() {
            keys.push(("[ ]", "next"));
        }
        if app.may_change && app.sends() {
            match app.latest().and_then(|now| now.held) {
                Some(0.0) => keys.push(("p", "go on")),
                Some(_) => keys.extend([("r", "release"), ("p", "pause")]),
                None => keys.push(("p", "pause")),
            }
            keys.extend([("s", "stop"), ("h", "hold")]);
        } else if app.may_change && phase == Phase::Preparing {
            keys.push(("s", "stop"));
        } else if app.may_change && phase == Phase::Draining {
            keys.push(("S", "stop at once"));
        }
        if app.back.is_none() && app.beginning().is_some() {
            keys.push(("b", "its beginning"));
        }
        if app.back.is_none() && app.latest().is_some() && phase != Phase::Finished {
            keys.push(("Space", "look back"));
        }
        if matches!(app.screen, Screen::Overview | Screen::Members) && app.has(Screen::Members) {
            keys.push(("o", "order"));
        }
        let zoom = if app.whole_test {
            "zoom in"
        } else {
            "zoom out"
        };
        keys.push(("z", zoom));
        keys
    }

    fn one_line(&self, area: Rect, buf: &mut Buffer) {
        let app = self.app;
        let notice = app.notice().or(app.silence.as_deref());
        let text = match (&app.question, notice) {
            _ if app.help => format!("Help needs {} columns and {} lines", LEAST.0, LEAST.1),
            (Some(question), _) => popup::short_question(question),
            _ if app.typing => {
                let filter = self.typed_filter();
                // Whoever types wants to see the end of it.
                let hidden = (width_of(filter) + 3).saturating_sub(area.width.into());
                let end: String = filter.chars().skip(hidden).collect();
                format!("/ {end}▏")
            }
            (None, Some(notice)) => notice.into(),
            (None, None) => self.in_short(),
        };
        clip(Line::from(text), area.width).render(row(area, 0), buf);
    }

    /// What somebody types to find something.
    fn typed_filter(&self) -> &str {
        match self.app.screen {
            Screen::Log => &self.app.log_filter,
            _ => &self.app.filter,
        }
    }

    fn in_short(&self) -> String {
        let app = self.app;
        let Some(now) = app.now() else {
            return "STARTING".into();
        };
        let f = &now.figures;
        let sent = fmt::known(f.sent, fmt::short);
        let figures = format!("{sent}/s p99 {} ms", fmt::ms(f.response.p99));
        if app.back.is_some() {
            return format!("BACK at {} {figures}", fmt::clock(now.at));
        }
        let word = app.moment().map_or(Word::Unknown, |m| m.word(&Place::Test));
        let state = self.state_in_words(now, now.at).0;
        match now.phase {
            _ if app.is_stale() => format!("{state} {figures}"),
            Phase::Warmup | Phase::Running if now.held.is_none() => {
                format!("{} {figures}", word.text())
            }
            Phase::Warmup | Phase::Running => format!("{state} {} {figures}", word.text()),
            Phase::Finished => match &app.outcome {
                Some(outcome) => format!("{state} {outcome}"),
                None => state,
            },
            _ => state,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_environment_says_what_the_terminal_can_show() {
        for (variables, colour, unicode) in [
            (&[("LANG", "de_DE.UTF-8")][..], true, true),
            (&[("LANG", "C"), ("LC_ALL", "C.utf8")], true, true),
            // The first one that is set counts.
            (&[("LANG", "en_US.UTF-8"), ("LC_ALL", "C")], true, false),
            (
                &[("LANG", "en_US.UTF-8"), ("LC_CTYPE", "POSIX")],
                true,
                false,
            ),
            (&[], true, false),
            (&[("LANG", "C.UTF-8"), ("NO_COLOR", "1")], false, true),
            (&[("LANG", "C.UTF-8"), ("TERM", "linux")], true, false),
            (&[("LANG", "C.UTF-8"), ("TERM", "screen")], true, true),
        ] {
            let look = Look::of(|name| {
                let mut all = variables.iter();
                Some(all.find(|(n, _)| *n == name)?.1.to_string())
            });
            assert_eq!(look, Look { colour, unicode }, "{variables:?}");
        }
    }
}
