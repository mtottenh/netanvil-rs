//! Where somebody is in the dashboard, and what the keys do. Knows nothing about the
//! terminal or the engine: keys come in, and what they ask for goes out.

use std::cell::RefCell;
use std::cmp::Reverse;
use std::rc::Rc;
use std::time::{Duration, Instant};

use netanvil_proto::live::{About, Figures, Kind, Phase, Role, Secs, Snapshot};
use netanvil_proto::log::Level;
use netanvil_types::text::printable;
use netanvil_types::{check_rps, ControllerType};

use crate::findings::{self, Problem, Topic, Word};
use crate::fmt;
use crate::model::{Entry, Model, Moment, Place};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Char(char),
    /// Together with the Ctrl key.
    Ctrl(char),
    Enter,
    Esc,
    Tab,
    BackTab,
    Backspace,
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Home,
    End,
}

/// What the test is told to do.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Command {
    /// Hold the rate, whatever the controller wants.
    Hold(f64),
    /// Leave the rate to the controller again.
    Release,
    /// Wait for the last requests, then end with a result.
    Stop,
    /// End with a result at once.
    StopNow,
}

impl Command {
    /// Whether the test shows that this was done.
    fn is_done(self, now: &Snapshot) -> bool {
        match (self, now.held) {
            // On its way as text it can lose its last digit.
            (Self::Hold(rate), Some(held)) => (held - rate).abs() <= 1e-9 * rate,
            (Self::Hold(_), None) => false,
            (Self::Release, held) => held.is_none(),
            (Self::Stop | Self::StopNow, _) => {
                matches!(now.phase, Phase::Draining | Phase::Finished)
            }
        }
    }
}

/// How a test goes on after a pause.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Resume {
    /// Somebody held it at this rate, and it is held there again.
    Held(f64),
    /// An adaptive controller goes on from this rate. By itself, it would begin again with
    /// its lowest one.
    From(f64),
    /// As the test is planned.
    Planned,
}

/// What a key asks for that the view cannot do itself.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Tell(Vec<Command>),
    /// Close the view. The test goes on.
    Leave,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Overview,
    /// The agents of a test, or the threads of an agent.
    Members,
    Latency,
    Failures,
    Control,
    Log,
}

impl Screen {
    pub const ALL: [Self; 6] = [
        Self::Overview,
        Self::Members,
        Self::Latency,
        Self::Failures,
        Self::Control,
        Self::Log,
    ];
}

/// Something on a screen that can be chosen, and opened with Enter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    Problem(Topic),
    Member(Place),
    Kind(Kind),
    Line(u64),
}

/// A question that has to be answered before anything happens.
#[derive(Debug, Clone, PartialEq)]
pub enum Question {
    Pause,
    GoOn,
    /// What was typed so far.
    Hold(String),
    Release,
    Stop,
    StopNow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    /// The worst first.
    Trouble,
    Name,
    /// The lowest first.
    Rate,
    /// The highest first.
    Late,
    P99,
}

impl Order {
    const ALL: [Self; 5] = [Self::Trouble, Self::Name, Self::Rate, Self::Late, Self::P99];
}

pub struct App {
    pub model: Model,
    pub place: Place,
    pub screen: Screen,
    /// `None` = whatever comes first, or the end of the log.
    pub chosen: Option<Item>,
    /// Looking back at the snapshot with this number.
    pub back: Option<u64>,
    /// The charts show the whole test instead of the latest intervals.
    pub whole_test: bool,
    pub order: Order,
    /// For agents and threads.
    pub filter: String,
    pub log_filter: String,
    pub level: Level,
    /// Every line of the log has a row of its own.
    pub unfolded: bool,
    pub typing: bool,
    pub question: Option<Question>,
    /// When it was asked.
    asked: Instant,
    pub help: bool,
    /// Whether whoever looks may also change the test.
    pub may_change: bool,
    /// What Ctrl-C does, for the help. That is up to whoever runs the view.
    pub ctrl_c: &'static str,
    /// Something that has to be said now.
    notice: Option<Notice>,
    /// Why there is nothing new, as long as that is so.
    pub silence: Option<String>,
    /// How the test has ended, in a sentence.
    pub outcome: Option<String>,
    /// Now, for the age of the figures and of questions.
    pub clock: Instant,
    /// Rows of the list on the screen, for PgUp and PgDn.
    pub page: usize,
    /// The rate that the test has, or had before its pause, as somebody has chosen it here.
    /// The snapshots after the one with this number know better.
    chosen_rate: Option<(u64, Rate)>,
    rows: RefCell<Option<(RowsOf, Rc<Vec<Row>>)>>,
}

struct Notice {
    text: String,
    since: Instant,
    /// Nobody knows whether this was done, except the snapshots after that one.
    doubt: Option<(Command, u64)>,
}

/// What the rate of a test is meant to be.
#[derive(Debug, Clone, Copy)]
struct Rate {
    per_sec: f64,
    is_held: bool,
}

impl Rate {
    fn of(now: &Snapshot) -> Self {
        let wants = now.control.as_ref().map(|control| control.wants);
        Self {
            per_sec: now.held.or(wants).or(now.figures.asked).unwrap_or(0.0),
            is_held: now.held.is_some(),
        }
    }
}

/// What the rows of the log depend on.
#[derive(Debug, Clone, PartialEq)]
struct RowsOf {
    written: u64,
    place: Place,
    level: Level,
    filter: String,
    unfolded: bool,
    until: Option<Secs>,
}

impl App {
    pub fn new(about: About, now: Instant) -> Self {
        let model = Model::new(about, now);
        Self {
            place: model.top(),
            model,
            screen: Screen::Overview,
            chosen: None,
            back: None,
            whole_test: false,
            order: Order::Trouble,
            filter: String::new(),
            log_filter: String::new(),
            level: Level::Info,
            unfolded: false,
            typing: false,
            question: None,
            asked: now,
            help: false,
            may_change: true,
            ctrl_c: "stop with a result; again: at once",
            notice: None,
            silence: None,
            outcome: None,
            clock: now,
            page: 10,
            chosen_rate: None,
            rows: RefCell::default(),
        }
    }

    /// The test is over, and has ended like this.
    pub fn end(&mut self, outcome: &str, arrived: Instant) {
        self.outcome = Some(printable(outcome).into_owned());
        self.silence = None;
        self.model.end(arrived);
    }

    /// There is nothing new, for this reason, until `silence` is cleared.
    pub fn fall_silent(&mut self, why: &str) {
        self.silence = Some(printable(why).into_owned());
    }

    /// Say something, until somebody presses a key.
    pub fn notify(&mut self, text: &str) {
        self.say(text, None);
    }

    /// Say that nobody knows whether this was done, until the test shows it.
    pub fn notify_doubt(&mut self, command: Command, text: &str) {
        self.say(text, Some((command, self.number())));
    }

    fn say(&mut self, text: &str, doubt: Option<(Command, u64)>) {
        self.notice = Some(Notice {
            text: printable(text).into_owned(),
            since: self.clock,
            doubt,
        });
    }

    /// It does not hide for long that there is nothing new, and says nothing that is not
    /// true any more.
    pub fn notice(&self) -> Option<&str> {
        let notice = self.notice.as_ref()?;
        let is_read = self.clock.saturating_duration_since(notice.since) >= NOTICE;
        let is_known = notice.doubt.is_some_and(|(command, number)| {
            let later = self.latest().filter(|now| now.number > number);
            later.is_some_and(|now| is_read || command.is_done(now))
        });
        let is_past = is_known || (is_read && self.silence.is_some());
        (!is_past).then_some(&notice.text)
    }

    /// Whether there should have been something new for a while. Then nobody knows how
    /// the test is.
    pub fn is_stale(&self) -> bool {
        let Some(now) = self.latest() else {
            return self.silence.is_some();
        };
        match now.phase {
            _ if self.back.is_some() => false,
            Phase::Warmup | Phase::Running => {
                let about = &self.model.about;
                let interval = match about.interval.unwrap_or(1.0) {
                    _ if now.interval > 0.0 => now.interval,
                    // Nothing was measured yet. A leader does not wait longer for its agents.
                    planned if about.on_agents => planned.min(3.0),
                    planned => planned,
                };
                // Three intervals without news are no accident. A leader waits a second for
                // the report of an agent that does not answer, and another one when it
                // tells it the rate.
                let longest = 3.0 * interval + if about.on_agents { 3.0 } else { 1.0 };
                let age = self.model.age(self.clock);
                age.is_some_and(|age| age > longest)
            }
            // There is not always something new to say.
            Phase::Preparing | Phase::Draining => self.silence.is_some(),
            Phase::Finished => false,
        }
    }

    pub fn is_top(&self) -> bool {
        self.place == self.model.top()
    }

    /// Where in the history the moment is that is looked at.
    pub fn index(&self) -> Option<usize> {
        let last = self.model.history.len().checked_sub(1)?;
        Some(match self.back {
            Some(number) => {
                let history = &self.model.history;
                let at = history.partition_point(|moment| moment.now.number < number);
                at.min(last)
            }
            None => last,
        })
    }

    pub fn moment(&self) -> Option<&Moment> {
        self.model.history.get(self.index()?)
    }

    pub fn now(&self) -> Option<&Snapshot> {
        self.moment().map(|moment| &moment.now)
    }

    /// The latest one, also while looking back.
    pub fn latest(&self) -> Option<&Snapshot> {
        self.model.history.back().map(|moment| &moment.now)
    }

    /// Of the latest snapshot.
    fn number(&self) -> u64 {
        self.latest().map_or(0, |now| now.number)
    }

    pub fn figures(&self) -> Option<&Figures> {
        self.moment()?.figures(&self.place)
    }

    /// What is shown, and what was before it, the latest first.
    pub fn back_from_here(&self) -> impl Iterator<Item = &Snapshot> {
        let until_here = self.index().map_or(0, |index| index + 1);
        let moments = self.model.history.iter().take(until_here);
        moments.rev().map(|moment| &moment.now)
    }

    /// What was before the moment that is shown.
    fn moment_before(&self) -> Option<&Moment> {
        self.model.history.get(self.index()?.checked_sub(1)?)
    }

    pub fn figures_before(&self, place: &Place) -> Option<&Figures> {
        self.moment_before()?.figures(place)
    }

    /// The rate that the controller has chosen before the one that is shown, unless
    /// somebody has held it then.
    pub fn wanted_before(&self) -> Option<f64> {
        let before = &self.moment_before()?.now;
        let control = before.control.as_ref().filter(|_| before.held.is_none())?;
        Some(control.wants)
    }

    /// Whether this screen makes sense here.
    pub fn has(&self, screen: Screen) -> bool {
        match screen {
            Screen::Overview | Screen::Log => true,
            Screen::Members | Screen::Latency | Screen::Failures => self.place.thread().is_none(),
            Screen::Control => self.is_top(),
        }
    }

    // --- What is on a screen -------------------------------------------------------

    pub fn members(&self) -> Vec<Place> {
        let Some(moment) = self.moment() else {
            return Vec::new();
        };
        let mut members: Vec<(Place, Word)> = moment
            .members(&self.place)
            .into_iter()
            .map(|place| {
                let word = moment.word(&place);
                (place, word)
            })
            .collect();
        if self.screen == Screen::Members && !self.filter.is_empty() {
            members.retain(|(place, word)| {
                matches(&format!("{} {}", place.name(), word.text()), &self.filter)
            });
        }
        let of = |place: &Place, pick: fn(&Figures) -> Option<f64>| {
            let value = moment.figures(place).and_then(pick);
            value.map(|value| (value * 1_000.0) as i64)
        };
        match self.order {
            Order::Trouble => members.sort_by_key(|(_, word)| *word),
            Order::Name => {}
            Order::Rate => {
                members.sort_by_key(|(place, _)| of(place, |f| f.sent).unwrap_or(i64::MAX))
            }
            Order::Late => members.sort_by_key(|(place, _)| Reverse(of(place, |f| f.late))),
            Order::P99 => {
                members.sort_by_key(|(place, _)| Reverse(of(place, |f| f.response.p99)));
            }
        }
        members.into_iter().map(|(place, _)| place).collect()
    }

    /// The problems in the place that is shown. Notes, and what an agent sees like
    /// most others, are only for who looks at that agent.
    pub fn problems(&self) -> Vec<&Problem> {
        let all = self.moment().map_or(&[][..], |moment| &moment.problems);
        let here = all.iter().filter(|p| self.place.contains(p.place()));
        let is_told = |p: &&Problem| match p.word() {
            Word::Note => *p.place() == self.place,
            _ => !p.is_part || self.place != Place::Test,
        };
        here.filter(is_told).collect()
    }

    /// The first problem of a place or in it. A thread has its own also if it is only
    /// one of many in the same trouble.
    pub fn trouble_of(&self, place: &Place) -> Option<Problem> {
        let moment = self.moment()?;
        let (Some(node), Some(thread)) = (place.node(), moment.thread(place)) else {
            let mut problems = moment.problems.iter();
            let first = problems.find(|p| p.word().is_trouble() && place.contains(p.place()));
            return first.cloned();
        };
        let mut problem = findings::of_thread(node, thread)?;
        let before = self.model.history.range(..=self.index()?).rev();
        let before = before.map_while(|m| m.thread(place)?.cause.map(|_| m.now.at));
        problem.since = before.last().unwrap_or(moment.now.at);
        Some(problem)
    }

    /// When what is chosen began, or was written.
    pub fn beginning(&self) -> Option<Secs> {
        let since = |place: &Place| self.trouble_of(place).map(|problem| problem.since);
        match self.current() {
            Some(Item::Problem(topic)) => {
                let mut problems = self.moment()?.problems.iter();
                problems.find(|p| p.topic == topic).map(|p| p.since)
            }
            Some(Item::Member(place)) => since(&place),
            Some(Item::Line(number)) => self.model.line(number).map(|line| line.at.floor()),
            _ => since(&self.place),
        }
    }

    pub fn is_about_here(&self, line: &Entry) -> bool {
        match &self.place {
            _ if self.is_top() => true,
            Place::Test => true,
            Place::Node(name) => {
                line.node.as_ref() == Some(name)
                    || (line.node.is_none() && mentions(&line.text, name))
            }
            Place::Thread(name, role) => {
                line.node.as_ref() == Some(name)
                    && (line.thread == Some(*role) || line.about == Some(*role))
            }
        }
    }

    /// The end of what was said until the moment that is looked at.
    pub fn until(&self) -> Option<Secs> {
        self.back.and_then(|_| self.now()).map(|now| now.at + 1.0)
    }

    /// The log as it is shown: the lines that belong here and pass the filter.
    pub fn rows(&self) -> Rc<Vec<Row>> {
        let of = RowsOf {
            written: self.model.written(),
            place: self.place.clone(),
            level: self.level,
            filter: self.log_filter.clone(),
            unfolded: self.unfolded,
            until: self.until(),
        };
        if let Some((known, rows)) = &*self.rows.borrow() {
            if *known == of {
                return rows.clone();
            }
        }
        let filter = self.log_filter.trim();
        let lines = self.model.log.iter().filter(|line| {
            line.level <= self.level
                && of.until.is_none_or(|until| line.at < until)
                && self.is_about_here(line)
                && (filter.is_empty() || matches(&whole(line), filter))
        });
        let rows = Rc::new(match self.unfolded {
            true => lines.map(Row::new).collect(),
            false => fold(lines),
        });
        *self.rows.borrow_mut() = Some((of, rows.clone()));
        rows
    }

    /// Everything that can be chosen here, from top to bottom.
    pub fn items(&self) -> Vec<Item> {
        let members = || self.members().into_iter().map(Item::Member);
        match self.screen {
            Screen::Overview if self.place.thread().is_some() => Vec::new(),
            Screen::Overview => {
                let problems = self.problems().into_iter();
                let problems = problems.map(|p| Item::Problem(p.topic.clone()));
                problems.chain(members()).collect()
            }
            Screen::Members | Screen::Latency => members().collect(),
            Screen::Failures => Kind::ALL.into_iter().map(Item::Kind).collect(),
            Screen::Control => Vec::new(),
            Screen::Log => self.rows().iter().map(|r| Item::Line(r.line)).collect(),
        }
    }

    /// The chosen item. Without a choice it is the first one, or what fails most. In
    /// the log there is none: it follows the end.
    pub fn current(&self) -> Option<Item> {
        let items = self.items();
        match &self.chosen {
            Some(item) if items.contains(item) => Some(item.clone()),
            _ => match self.screen {
                Screen::Log => None,
                Screen::Failures => self.what_fails_most().map(Item::Kind),
                _ => items.into_iter().next(),
            },
        }
    }

    fn what_fails_most(&self) -> Option<Kind> {
        let figures = self.figures();
        let failed = |kind| figures.and_then(|f| f.failed(kind)).unwrap_or_default();
        // The first of those that are equal.
        let kinds = Kind::ALL.into_iter().rev();
        kinds.max_by_key(|kind| failed(*kind).total)
    }

    // --- Going somewhere -----------------------------------------------------------

    pub fn go(&mut self, place: Place, screen: Screen) {
        self.place = place;
        self.chosen = None;
        self.typing = false;
        self.screen = match self.has(screen) {
            true => screen,
            false => Screen::Overview,
        };
    }

    fn show(&mut self, screen: Screen) {
        if self.has(screen) && self.screen != screen {
            self.screen = screen;
            self.chosen = None;
        }
    }

    fn open(&mut self, item: Item) {
        match item {
            // A problem of the place itself: to the screen that shows more about it.
            Item::Problem(topic) if topic.place == self.place => {
                self.show(match topic.word {
                    Word::Fails | Word::Low => Screen::Failures,
                    Word::Slow | Word::Late | Word::Waits => Screen::Latency,
                    _ => Screen::Log,
                });
            }
            Item::Problem(Topic { place, .. }) | Item::Member(place) => {
                self.go(place, Screen::Overview);
            }
            Item::Kind(_) => {}
            Item::Line(number) => {
                let rows = self.rows();
                if rows.iter().any(|row| row.line == number && row.lines > 1) {
                    self.unfolded = true;
                    return;
                }
                let Some(place) = self.model.line(number).and_then(place_of) else {
                    return;
                };
                let is_there = self.moment().is_some_and(|m| m.figures(&place).is_some());
                if place != self.place && is_there {
                    self.go(place, Screen::Overview);
                }
            }
        }
    }

    /// Undo the last step that made the view narrower.
    fn up(&mut self) {
        let filter = match self.screen {
            Screen::Log => &mut self.log_filter,
            _ => &mut self.filter,
        };
        if self.back.is_some() {
            self.back = None;
        } else if !filter.is_empty() && matches!(self.screen, Screen::Log | Screen::Members) {
            filter.clear();
        } else if self.screen != Screen::Overview {
            self.show(Screen::Overview);
        } else if !self.is_top() {
            let from = self.place.clone();
            let place = match &from {
                Place::Thread(node, _) => Place::Node(node.clone()),
                _ => Place::Test,
            };
            self.go(place, Screen::Overview);
            self.chosen = Some(Item::Member(from));
        }
    }

    fn step(&mut self, by: isize) {
        let items = self.items();
        if items.is_empty() {
            return;
        }
        let last = items.len() as isize - 1;
        let at = self
            .current()
            .and_then(|item| items.iter().position(|i| *i == item));
        let at = at.map_or(last + 1, |at| at as isize);
        let to = at.saturating_add(by);
        // Past the end of the log is where it goes on.
        self.chosen = match self.screen {
            Screen::Log if to > last => None,
            _ => Some(items[to.clamp(0, last) as usize].clone()),
        };
    }

    /// The next agent or thread, on the same screen.
    fn beside(&mut self, by: isize) {
        let around = match &self.place {
            Place::Test => return,
            Place::Node(_) => Place::Test,
            Place::Thread(name, _) => Place::Node(name.clone()),
        };
        let beside = self.moment().map(|moment| moment.members(&around));
        let beside = beside.unwrap_or_default();
        let Some(at) = beside.iter().position(|place| *place == self.place) else {
            return;
        };
        let to = (at as isize + by).rem_euclid(beside.len() as isize);
        self.place = beside[to as usize].clone();
        self.chosen = None;
    }

    fn look_back(&mut self, by: isize) {
        let Some(at) = self.index() else { return };
        let last = self.model.history.len() - 1;
        self.look_at(at.saturating_add_signed(by), last);
    }

    fn look_at(&mut self, to: usize, last: usize) {
        self.back = (to < last).then(|| self.model.history[to].now.number);
        if self.screen == Screen::Log {
            self.chosen = None;
        }
    }

    // --- Keys ----------------------------------------------------------------------

    pub fn key(&mut self, key: Key) -> Option<Action> {
        self.notice = None;
        if self.help {
            self.help = false;
            return None;
        }
        if let Some(question) = self.question.take() {
            let is_too_fast = self.clock.saturating_duration_since(self.asked) < TO_READ;
            // A rate has to be typed, so no digit of it may be lost.
            if is_too_fast && !matches!(question, Question::Hold(_)) {
                self.question = Some(question);
                return None;
            }
            return self.answer(question, key).map(Action::Tell);
        }
        if self.typing {
            self.type_filter(key);
            return None;
        }
        let page = self.page.max(1) as isize;
        match key {
            Key::Up | Key::Char('k') => self.step(-1),
            Key::Down | Key::Char('j') => self.step(1),
            Key::PageUp => self.step(-page),
            Key::PageDown => self.step(page),
            Key::Home | Key::Char('g') => self.step(isize::MIN / 2),
            Key::End | Key::Char('G') => self.step(isize::MAX / 2),
            Key::Enter => {
                if let Some(item) = self.current() {
                    self.open(item);
                }
            }
            Key::Esc | Key::Backspace => self.up(),
            Key::Tab | Key::BackTab => {
                let here = Screen::ALL.into_iter().filter(|screen| self.has(*screen));
                let here: Vec<_> = here.collect();
                let at = here.iter().position(|screen| *screen == self.screen);
                let by = if key == Key::Tab { 1 } else { here.len() - 1 };
                self.show(here[(at.unwrap_or(0) + by) % here.len()]);
            }
            Key::Char(c @ '1'..='6') => self.show(Screen::ALL[c as usize - '1' as usize]),
            Key::Char('[') => self.beside(-1),
            Key::Char(']') => self.beside(1),
            Key::Char('l') => match self.current() {
                Some(Item::Problem(Topic { place, .. })) => self.go(place, Screen::Log),
                // The first one is not meant if nobody has chosen it and it is fine.
                Some(Item::Member(place))
                    if self.chosen.is_some() || self.trouble_of(&place).is_some() =>
                {
                    self.go(place, Screen::Log);
                }
                _ => self.show(Screen::Log),
            },
            Key::Left => self.look_back(-1),
            Key::Right => self.look_back(1),
            Key::Char(' ') => {
                self.back = match self.back {
                    Some(_) => None,
                    None => self.now().map(|now| now.number),
                }
            }
            Key::Char('b') => {
                let history = &self.model.history;
                let last = history.len().checked_sub(1);
                if let Some((since, last)) = self.beginning().zip(last) {
                    let at = history.partition_point(|moment| moment.now.at < since);
                    self.look_at(at, last);
                }
            }
            Key::Char('z') => self.whole_test = !self.whole_test,
            Key::Char('/') => match self.screen {
                Screen::Log => self.typing = true,
                _ if self.has(Screen::Members) => {
                    self.show(Screen::Members);
                    self.typing = true;
                }
                _ => {}
            },
            Key::Char('o') if self.has(Screen::Members) => {
                let at = Order::ALL.iter().position(|order| *order == self.order);
                self.order = Order::ALL[(at.unwrap_or(0) + 1) % Order::ALL.len()];
            }
            Key::Char(c @ ('e' | 'w' | 'i' | 'd')) if self.screen == Screen::Log => {
                self.level = match c {
                    'e' => Level::Error,
                    'w' => Level::Warn,
                    'i' => Level::Info,
                    _ => Level::Trace,
                }
            }
            Key::Char('f') if self.screen == Screen::Log => self.unfolded = !self.unfolded,
            Key::Char('?') => self.help = true,
            Key::Char('q') => return Some(Action::Leave),
            Key::Char(c @ ('p' | 'h' | 'r' | 's' | 'S')) => self.ask(c),
            _ => {}
        }
        None
    }

    /// Text that was pasted. It is no answer to anything, and no key, but its first line
    /// is typed where something can be typed. Several would make one that nobody meant.
    pub fn paste(&mut self, text: &str) {
        let mut lines = text.split(['\r', '\n']).map(str::trim);
        let line = lines.find(|line| !line.is_empty()).unwrap_or_default();
        let text = line.chars().filter(|c| !c.is_control());
        if let Some(Question::Hold(typed)) = &mut self.question {
            typed.extend(text.take(MAX_RATE.saturating_sub(typed.len())));
        } else if self.typing {
            let filter = self.typed_filter();
            filter.extend(text.take(MAX_FILTER.saturating_sub(filter.len())));
        }
    }

    fn typed_filter(&mut self) -> &mut String {
        match self.screen {
            Screen::Log => &mut self.log_filter,
            _ => &mut self.filter,
        }
    }

    fn type_filter(&mut self, key: Key) {
        let filter = self.typed_filter();
        match key {
            Key::Char(c) if filter.len() < MAX_FILTER => filter.push(c),
            Key::Backspace => {
                filter.pop();
            }
            Key::Esc => {
                filter.clear();
                self.typing = false;
            }
            Key::Enter => self.typing = false,
            Key::Up | Key::Down => {
                self.typing = false;
                self.key(key);
            }
            _ => {}
        }
    }

    // --- Changing the test -----------------------------------------------------------

    /// Whether the test still takes commands about its rate.
    pub fn sends(&self) -> bool {
        let phase = self.latest().map(|now| now.phase);
        matches!(phase, Some(Phase::Warmup | Phase::Running))
    }

    fn ask(&mut self, key: char) {
        if !self.may_change {
            self.notify("Your certificate may look at this test, but not change it.");
            return;
        }
        let (sends, now) = (self.sends(), self.latest());
        let held = now.and_then(|now| now.held);
        let phase = now.map_or(Phase::Preparing, |now| now.phase);
        self.asked = self.clock;
        self.question = match key {
            // Also while it waits for the last requests.
            'S' if phase != Phase::Finished => Some(Question::StopNow),
            's' if phase == Phase::Preparing => Some(Question::Stop),
            _ if !sends => None,
            'p' if held == Some(0.0) => Some(Question::GoOn),
            'p' => Some(Question::Pause),
            'h' => Some(Question::Hold(String::new())),
            'r' if held.is_some() => Some(Question::Release),
            's' => Some(Question::Stop),
            _ => None,
        };
        if self.question.is_none() {
            self.notify(match key {
                'r' if sends => "Nobody holds the rate, so there is nothing to release.",
                _ if phase == Phase::Preparing => "The test has not started yet.",
                _ => "Nothing is sent any more.",
            });
        }
    }

    fn answer(&mut self, question: Question, key: Key) -> Option<Vec<Command>> {
        if let Question::Hold(typed) = question {
            return self.type_rate(typed, key);
        }
        // Not Enter: whoever types `ls` in the wrong window must not stop a test.
        if !matches!(key, Key::Char('y' | 'Y')) {
            return None;
        }
        Some(match question {
            Question::Pause => self.hold(0.0),
            Question::GoOn => {
                let resume = self.resume();
                self.choose(self.rate_before_pause());
                match resume {
                    Resume::Held(rate) => vec![Command::Hold(rate)],
                    // The controller goes on from the rate that was held last.
                    Resume::From(rate) => vec![Command::Hold(rate), Command::Release],
                    Resume::Planned => vec![Command::Release],
                }
            }
            Question::Release => {
                let released = self.latest().map(|now| {
                    Rate::of(&Snapshot {
                        held: None,
                        ..now.clone()
                    })
                });
                self.choose(released);
                vec![Command::Release]
            }
            Question::StopNow => vec![Command::StopNow],
            Question::Stop | Question::Hold(_) => vec![Command::Stop],
        })
    }

    fn hold(&mut self, rate: f64) -> Vec<Command> {
        let is_pause = rate == 0.0;
        self.choose(match is_pause {
            true => self.rate_before_pause(),
            false => Some(Rate {
                per_sec: rate,
                is_held: true,
            }),
        });
        vec![Command::Hold(rate)]
    }

    fn choose(&mut self, rate: Option<Rate>) {
        self.chosen_rate = rate.map(|rate| (self.number(), rate));
    }

    /// The rate that the test has if it does not pause.
    fn rate_before_pause(&self) -> Option<Rate> {
        let mut history = self.model.history.iter().rev().map(|moment| &moment.now);
        let seen = history.find(|now| now.held != Some(0.0));
        match self.chosen_rate {
            // Nobody has changed it since then. The history does not show it yet, or keeps
            // only some moments of that time.
            Some((number, rate)) if seen.is_none_or(|seen| seen.number <= number) => Some(rate),
            _ => seen.map(Rate::of),
        }
    }

    pub fn resume(&self) -> Resume {
        let control = self.latest().and_then(|now| now.control.as_ref());
        let is_adaptive = control.is_some_and(|control| control.kind == ControllerType::Arbiter);
        match self.rate_before_pause() {
            Some(rate) if rate.is_held => Resume::Held(rate.per_sec),
            Some(rate) if is_adaptive && rate.per_sec > 0.0 => Resume::From(rate.per_sec),
            _ => Resume::Planned,
        }
    }

    /// The view says what the text means, or that it is no rate. Nothing that is typed
    /// closes the question, because the rest would be taken as other keys.
    fn type_rate(&mut self, mut typed: String, key: Key) -> Option<Vec<Command>> {
        match key {
            Key::Esc => return None,
            Key::Char(c) if typed.len() < MAX_RATE && !c.is_control() => typed.push(c),
            Key::Backspace => {
                typed.pop();
            }
            Key::Enter => {
                if let Some(rate) = rate_of(&typed) {
                    return Some(self.hold(rate));
                }
            }
            _ => {}
        }
        self.question = Some(Question::Hold(typed));
        None
    }
}

const MAX_FILTER: usize = 200;
/// Of a rate that is typed.
const MAX_RATE: usize = 16;
/// Nobody answers a question faster than this. Whoever types `systemctl` in the
/// wrong window has not read it.
const TO_READ: Duration = Duration::from_millis(300);
/// Then somebody has read a line at the bottom.
const NOTICE: Duration = Duration::from_secs(10);

/// The rate that was typed, if a test can have it: `1500`, `1,500`, `1.5k` or `2M`,
/// with `/s` or without.
pub fn rate_of(typed: &str) -> Option<f64> {
    let typed = typed.to_ascii_lowercase().replace(['_', ' '], "");
    let number = ["/s", "rps"]
        .iter()
        .find_map(|unit| typed.strip_suffix(unit));
    let number = number.unwrap_or(&typed);
    let (number, times) = match (number.strip_suffix('k'), number.strip_suffix('m')) {
        (Some(thousands), _) => (thousands, 1e3),
        (_, Some(millions)) => (millions, 1e6),
        _ => (number, 1.0),
    };
    // 1,5 is 1.5 to some people, and 15 to nobody.
    let is_group = |group: &str| {
        let (digits, rest) = group.split_at_checked(3).unwrap_or(("", ""));
        digits.bytes().all(|b| b.is_ascii_digit())
            && !digits.is_empty()
            && (rest.is_empty() || rest.starts_with('.'))
    };
    let is_number = number.starts_with(|c: char| c.is_ascii_digit() || c == '.')
        && number.split(',').skip(1).all(is_group);
    let rate = number.replace(',', "").parse::<f64>().ok()? * times;
    (is_number && check_rps("rate", rate).is_ok()).then_some(rate)
}

/// Where the thread or agent is that a line is about.
pub fn place_of(line: &Entry) -> Option<Place> {
    let node = line.node.clone()?;
    Some(match line.of_thread() {
        Some(role) => Place::Thread(node, role),
        None => Place::Node(node),
    })
}

/// Whether the text has this name in it, and not just a longer one.
fn mentions(text: &str, name: &str) -> bool {
    let goes_on = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || "-_.".contains(c));
    let mut found = text.match_indices(name);
    !name.is_empty()
        && found.any(|(at, name)| {
            let after = text[at + name.len()..].chars().next();
            !goes_on(text[..at].chars().next_back()) && !goes_on(after)
        })
}

/// A row of the log: a line, and those that say the same at the same time.
#[derive(Debug, Clone)]
pub struct Row {
    /// Number of the first line.
    pub line: u64,
    pub lines: usize,
    /// The agents and threads that say it, as far as they are known.
    pub nodes: Vec<String>,
    pub threads: Vec<Role>,
    level: Level,
    noticed: Option<Word>,
    says: String,
    last: Secs,
}

impl Row {
    fn new(line: &Entry) -> Self {
        // Numbers make no difference.
        let mut says = String::with_capacity(line.text.len());
        for c in line.text.chars() {
            match c {
                '0'..='9' if says.ends_with('#') => {}
                '0'..='9' => says.push('#'),
                c => says.push(c),
            }
        }
        Self {
            line: line.number,
            lines: 1,
            nodes: line.node.iter().cloned().collect(),
            threads: line.thread.into_iter().collect(),
            level: line.level,
            noticed: line.noticed,
            says,
            last: line.at,
        }
    }

    fn is_like(&self, other: &Self) -> bool {
        self.level == other.level && self.noticed == other.noticed && self.says == other.says
    }
}

/// Seconds between lines that belong together.
const TOGETHER: Secs = 2.0;

pub fn fold<'a>(lines: impl Iterator<Item = &'a Entry>) -> Vec<Row> {
    let mut rows: Vec<Row> = Vec::new();
    for line in lines {
        let new = Row::new(line);
        let mut latest = rows.iter_mut().rev().take(40);
        let same = latest.find(|row| row.last + TOGETHER >= line.at && row.is_like(&new));
        let Some(row) = same else {
            rows.push(new);
            continue;
        };
        row.lines += 1;
        row.last = line.at;
        for node in new.nodes {
            if !row.nodes.contains(&node) {
                row.nodes.push(node);
            }
        }
        for thread in new.threads {
            if !row.threads.contains(&thread) {
                row.threads.push(thread);
            }
        }
    }
    rows
}

/// A line as it is searched.
fn whole(line: &Entry) -> String {
    let node = line.node.as_deref().unwrap_or("leader");
    let thread = line
        .of_thread()
        .map_or(String::new(), |role| role.to_string());
    let word = line.noticed.map_or("", Word::text);
    let (at, level) = (fmt::clock(line.at), name_of_level(line.level));
    format!("{at} {node} {thread} {level} {word} {}", line.text)
}

pub fn name_of_level(level: Level) -> &'static str {
    match level {
        Level::Error => "ERROR",
        Level::Warn => "WARN",
        Level::Info => "INFO",
        Level::Debug => "DEBUG",
        Level::Trace => "TRACE",
    }
}

/// Every word has to be there, and none that begins with `!`.
pub fn matches(text: &str, filter: &str) -> bool {
    let text = text.to_lowercase();
    let filter = filter.to_lowercase();
    let mut words = filter.split_whitespace();
    words.all(|word| match word.strip_prefix('!') {
        Some("") => true,
        Some(word) => !text.contains(word),
        None => text.contains(word),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rate_can_be_typed_in_many_ways() {
        let typed = [
            ("500", 500.0),
            ("0", 0.0),
            (".5", 0.5),
            ("0.000001", 1e-6),
            ("12,000", 12_000.0),
            ("1,234,567.5", 1_234_567.5),
            ("12_000", 12_000.0),
            ("12 000", 12_000.0),
            (" 500 ", 500.0),
            ("1.5k", 1_500.0),
            ("2M", 2e6),
            ("1e3", 1_000.0),
            ("500/s", 500.0),
            ("1.5k rps", 1_500.0),
        ];
        for (text, rate) in typed {
            assert_eq!(rate_of(text), Some(rate), "{text:?}");
        }
        for text in [
            "", " ", "k", "/s", "-5", "+5", "1,5", "1,50", "12,0000", "1,,000", "1.2.3", "5x",
            "nan", "inf", "infinity", "1e400", "1e10", "2000M", "1e-9", "0x10", "١٢",
            // Not in the middle of a character.
            "1,00é", "1,é", "é",
        ] {
            assert_eq!(rate_of(text), None, "{text:?}");
        }
    }
}
