//! What the view knows about a test: its latest snapshot, those before, what is wrong
//! in each of them, and the log.
//!
//! The types of a snapshot are those of [`netanvil_proto::watch`], for a test on this
//! machine, one on many agents, and one that is watched from elsewhere.

use std::cmp::Ordering;
use std::collections::{BTreeSet, VecDeque};
use std::time::{Duration, Instant};

use netanvil_proto::history::History;
use netanvil_proto::log::{Level, Line};
use netanvil_proto::watch::{
    About, Control, Figures, Node, Phase, Role, Secs, Snapshot, State, Thread,
};
use netanvil_types::text::printable;

use crate::findings::{self, waits_for_connections, Problem, Word};
use crate::fmt;

/// The name of the only node of a test without agents.
pub const THIS_MACHINE: &str = "this machine";

/// Somewhere to look at.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Place {
    Test,
    /// An agent, or the only machine.
    Node(String),
    Thread(String, Role),
}

impl Place {
    pub fn node(&self) -> Option<&str> {
        match self {
            Self::Test => None,
            Self::Node(name) | Self::Thread(name, _) => Some(name),
        }
    }

    pub fn thread(&self) -> Option<Role> {
        match self {
            Self::Thread(_, role) => Some(*role),
            _ => None,
        }
    }

    /// Whether `other` is this place or part of it.
    pub fn contains(&self, other: &Self) -> bool {
        match self {
            Self::Test => true,
            Self::Node(name) => other.node() == Some(name),
            Self::Thread(..) => self == other,
        }
    }

    /// The last part of it.
    pub fn name(&self) -> String {
        match self {
            Self::Test => "the test".into(),
            Self::Node(name) => name.clone(),
            Self::Thread(_, role) => role.to_string(),
        }
    }
}

/// A snapshot and what is wrong in it.
#[derive(Debug, Clone)]
pub struct Moment {
    pub now: Snapshot,
    /// Worst first.
    pub problems: Vec<Problem>,
    /// Those that go on behind a worse one, which is all that is said about them now.
    pub(crate) hidden: Vec<Problem>,
    /// How each node is, in their order.
    pub words: Vec<Word>,
    /// Only threads in trouble are left, or none.
    pub(crate) is_reduced: bool,
}

/// Whether an earlier problem is this one now, of which more is known: of a thread and not of
/// the whole agent, of an agent that was silent and is lost now, or of requests that have
/// waited for a connection for too long.
fn is_known_better(earlier: &Problem, now: &Problem) -> bool {
    let is_same = match now.word() {
        Word::Lost => earlier.word() <= Word::Silent,
        _ if now.topic.side != earlier.topic.side => false,
        Word::Fails if earlier.word() == Word::Waits => true,
        word => word == earlier.word(),
    };
    let (here, there) = (earlier.place(), now.place());
    // What the whole test has says nothing about one of its agents.
    is_same && (here.contains(there) || there.contains(here) && *there != Place::Test)
}

pub(crate) fn figures_of<'a>(now: &'a Snapshot, place: &Place) -> Option<&'a Figures> {
    match place {
        Place::Test => Some(&now.figures),
        Place::Node(name) => now.node(name).map(|node| &node.figures),
        Place::Thread(..) => thread_of(now, place).map(|thread| &thread.figures),
    }
}

fn thread_of<'a>(now: &'a Snapshot, place: &Place) -> Option<&'a Thread> {
    now.node(place.node()?)?.thread(place.thread()?)
}

impl Moment {
    fn all_problems(&self) -> impl Iterator<Item = &Problem> {
        self.problems.iter().chain(&self.hidden)
    }

    /// Of the problems in this moment, those that go on in the next one behind others.
    fn hidden_in(&self, now: &Snapshot, problems: &[Problem]) -> Vec<Problem> {
        let is_known = |p: &Problem| {
            let is_same = |now: &Problem| now.topic == p.topic || is_known_better(p, now);
            problems.iter().any(is_same)
        };
        // If nothing is answered any more, requests wait for a connection all the same.
        let goes_on = |p: &&Problem| {
            let figures = figures_of(now, p.place());
            p.word() == Word::Waits && figures.is_some_and(waits_for_connections) && !is_known(p)
        };
        self.all_problems().filter(goes_on).cloned().collect()
    }

    pub fn figures(&self, place: &Place) -> Option<&Figures> {
        figures_of(&self.now, place)
    }

    pub fn thread(&self, place: &Place) -> Option<&Thread> {
        thread_of(&self.now, place)
    }

    pub fn word(&self, place: &Place) -> Word {
        match place {
            Place::Test => {
                let problems = self.problems.iter().map(Problem::word);
                let words = self.words.iter().copied();
                problems.chain(words).min().unwrap_or(Word::Unknown)
            }
            Place::Node(name) => {
                let nodes = self.now.nodes.iter().zip(&self.words);
                let mut nodes = nodes.filter(|(node, _)| node.name == *name);
                nodes.next().map_or(Word::Unknown, |(_, word)| *word)
            }
            Place::Thread(..) => self
                .thread(place)
                .map_or(Word::Unknown, findings::word_of_thread),
        }
    }

    /// Everything of which `place` consists: agents or threads.
    pub fn members(&self, place: &Place) -> Vec<Place> {
        match place {
            Place::Test => {
                let nodes = self.now.nodes.iter();
                nodes.map(|node| Place::Node(node.name.clone())).collect()
            }
            Place::Node(name) => {
                let node = self.now.node(name);
                let threads = node.map_or(&[][..], |node| &node.threads).iter();
                let threads = threads.map(|thread| Place::Thread(name.clone(), thread.role));
                threads.collect()
            }
            Place::Thread(..) => Vec::new(),
        }
    }
}

pub fn workers(node: &Node) -> impl Iterator<Item = &Thread> {
    let threads = node.threads.iter();
    threads.filter(|thread| matches!(thread.role, Role::Worker(_)))
}

/// Whether some of its threads are not there, because they were in no trouble.
pub fn is_reduced(node: &Node) -> bool {
    workers(node).count() < node.busy.len()
}

/// A line of the log.
#[derive(Debug, Clone)]
pub struct Entry {
    pub number: u64,
    pub at: Secs,
    pub level: Level,
    /// `None` = the leader, or the view if it is `noticed`.
    pub node: Option<String>,
    /// The program with the view has written it, and only watches.
    pub is_watch: bool,
    /// The thread that has written it.
    pub thread: Option<Role>,
    pub text: String,
    /// The view itself says this. Everything else is what the programs say.
    pub noticed: Option<Word>,
    /// The worker that the text speaks of.
    pub about: Option<Role>,
}

impl Entry {
    /// The thread that it is about.
    pub fn of_thread(&self) -> Option<Role> {
        self.about.or(self.thread)
    }

    /// The program that has written it: an agent, or the name of a command.
    pub fn writer(&self) -> &str {
        match &self.node {
            Some(node) => node,
            None if self.is_watch => "watch",
            None => "leader",
        }
    }
}

pub struct Model {
    pub about: About,
    pub history: History<Moment>,
    /// In the order of time.
    pub log: VecDeque<Entry>,
    /// Counts what is written to the log.
    written: u64,
    /// Where times in the log begin: when the test began to send, or this model if
    /// that is not known yet.
    zero: Instant,
    has_begun: bool,
    /// When the latest snapshot was taken.
    taken: Instant,
}

/// Intervals without a problem that do not end it.
const PATIENCE: usize = 3;
/// Moments and lines that are kept.
const MOMENTS: usize = 1_000;
const LINES: usize = 5_000;
/// The oldest line can be that old, in seconds: 99 hours.
const OLDEST: f64 = 99.0 * 3_600.0;
/// Threads take most of the room, so only the latest moments have all of them.
const MOST_THREADS: usize = 50_000;
const THREADS_FOR: usize = 100;
const THREADS_AT_LEAST_FOR: usize = 10;

impl Model {
    pub fn new(about: About, now: Instant) -> Self {
        let mut model = Self {
            about: About::default(),
            history: History::new(MOMENTS),
            log: VecDeque::new(),
            written: 0,
            zero: now,
            has_begun: false,
            taken: now,
        };
        model.describe(about);
        model
    }

    pub fn describe(&mut self, mut about: About) {
        about.make_harmless();
        self.about = about;
    }

    /// The top of what there is to see: a test without agents begins at its machine.
    pub fn top(&self) -> Place {
        match self.about.on_agents {
            true => Place::Test,
            false => Place::Node(THIS_MACHINE.into()),
        }
    }

    /// Those of the agents.
    pub fn names(&self) -> Vec<&str> {
        let nodes = self.history.back().filter(|_| self.about.on_agents);
        let nodes = nodes.into_iter().flat_map(|last| &last.now.nodes);
        nodes.map(|node| &*node.name).collect()
    }

    /// The time of the test, `None` before it begins to send.
    pub fn time(&self, now: Instant) -> Option<Secs> {
        self.has_begun.then(|| seconds(self.zero, now))
    }

    /// How old the latest figures are.
    pub fn age(&self, now: Instant) -> Option<Secs> {
        let last = self.history.back()?;
        Some(seconds(self.taken, now).max(0.0) + last.now.lag)
    }

    /// The most that this test was asked for so far, or is planned.
    pub fn planned_rate(&self) -> Option<f64> {
        let last = self.history.back()?;
        let control = last.now.control.as_ref()?;
        let planned = control.plan.as_ref().map(|plan| plan.most);
        let rates = planned.into_iter().chain(control.most);
        let rates = rates.chain([control.wants]);
        Some(rates.fold(0.0, f64::max))
    }

    /// Take in what is new. The latest snapshot can come again with the threads of an
    /// agent that somebody has just opened.
    pub fn push(&mut self, mut now: Snapshot, arrived: Instant) {
        now.make_harmless();
        let last = self.history.back().map(|moment| &moment.now);
        match last.map(|last| now.number.cmp(&last.number)) {
            Some(Ordering::Less) => return,
            Some(Ordering::Equal) => return self.add_threads(now),
            _ => {}
        }
        // Nothing in these is worth to be looked at again.
        let is_replaced = last.is_some_and(|last| match last.phase {
            Phase::Draining => now.phase == Phase::Draining,
            phase => phase == Phase::Preparing,
        });
        let at = self.note_time(&now, arrived);
        let (mut problems, words) = findings::find(&self.about, &now, &self.history);
        for problem in &mut problems {
            let earlier = self.history.iter().rev().take(PATIENCE);
            let mut known = earlier.flat_map(Moment::all_problems);
            let known = known.find(|earlier| earlier.topic == problem.topic);
            let known = known.map(|earlier| (earlier.since, earlier.is_told));
            (problem.since, problem.is_told) = known.unwrap_or((at, false));
        }
        let last = self.history.back();
        let hidden = last.map_or(Vec::new(), |last| last.hidden_in(&now, &problems));
        self.tell(at, &mut problems, &hidden);
        if is_replaced {
            self.history.pop();
        }
        let moment = Moment {
            now,
            problems,
            hidden,
            words,
            is_reduced: false,
        };
        self.history.push(moment, |moment| {
            let worst = moment.problems.first().map(Problem::word);
            std::cmp::Reverse(worst.unwrap_or(Word::Ok))
        });
        self.forget_threads();
    }

    /// The test is over. If nobody has told how it was then, the last moment is the end of
    /// what is known.
    pub fn end(&mut self, arrived: Instant) {
        let last = self.history.back().map(|moment| &moment.now);
        let last = last.cloned().unwrap_or_default();
        if last.phase == Phase::Finished {
            return;
        }
        let nodes = last.nodes.into_iter().map(|node| Node {
            state: match node.state {
                State::Lost | State::Failed => node.state,
                _ => State::Finished,
            },
            name: node.name,
            age: node.age,
            error: node.error,
            ..Default::default()
        });
        let end = Snapshot {
            number: last.number + 1,
            at: last.at,
            phase: Phase::Finished,
            nodes: nodes.collect(),
            ..Default::default()
        };
        self.push(end, arrived);
    }

    /// Only those in trouble are known of the other agents.
    fn add_threads(&mut self, now: Snapshot) {
        let Some(last) = self.history.iter_mut().next_back() else {
            return;
        };
        for node in now.nodes {
            let mut known = last.now.nodes.iter_mut();
            let known = known.find(|known| known.name == node.name);
            if let Some(known) = known.filter(|k| k.threads.len() < node.threads.len()) {
                known.threads = node.threads;
            }
        }
    }

    /// Take in what the controller does, and the rate that somebody holds. That can be
    /// later than the latest snapshot.
    pub fn set_control(&mut self, control: Option<Control>, held: Option<f64>) {
        if let Some(moment) = self.history.iter_mut().next_back() {
            (moment.now.control, moment.now.held) = (control, held);
            moment.now.make_harmless();
        }
    }

    /// Returns the time in the log.
    fn note_time(&mut self, now: &Snapshot, arrived: Instant) -> Secs {
        let at = Duration::from_secs_f64(now.at);
        // Only a clock that has just begun does not go back that far.
        let began = arrived.checked_sub(at).unwrap_or(self.zero);
        if now.phase == Phase::Preparing {
            self.taken = arrived;
            return seconds(self.zero, arrived);
        }
        if !self.has_begun {
            self.has_begun = true;
            let earlier = seconds(self.zero, began);
            self.zero = began;
            self.log.iter_mut().for_each(|line| line.at -= earlier);
            let known = self.history.iter_mut();
            let known = known.flat_map(|moment| &mut moment.problems);
            known.for_each(|problem| problem.since -= earlier);
        }
        // Each was on its way for a while: the fastest one knows best.
        self.zero = self.zero.min(began);
        self.taken = self.zero + at;
        now.at
    }

    fn forget_threads(&mut self) {
        let mut threads = 0;
        for (age, moment) in self.history.iter_mut().rev().enumerate() {
            let nodes = moment.now.nodes.iter();
            threads += nodes.map(|node| node.threads.len()).sum::<usize>();
            let fits = threads <= MOST_THREADS || age < THREADS_AT_LEAST_FOR;
            if fits && age < THREADS_FOR {
                continue;
            }
            // Then all those before are, too.
            if std::mem::replace(&mut moment.is_reduced, true) {
                break;
            }
            moment.now.forget_threads();
        }
    }

    /// The log says when a problem began, and when it was over. As long as most agents have
    /// it, that is said once, for the whole test.
    fn tell(&mut self, at: Secs, problems: &mut [Problem], hidden: &[Problem]) {
        let with_numbers = || problems.iter().enumerate();
        let is_for_the_log = |p: &Problem| p.word().is_trouble() && !p.is_part;
        let begin_now = with_numbers().filter(|(_, p)| is_for_the_log(p) && p.since == at);
        let mut begun: Vec<_> = begin_now.map(|(number, _)| (at, number)).collect();
        let mut news = Vec::new();
        if let Some(first) = self.history.len().checked_sub(PATIENCE) {
            let then = &self.history[first];
            let later = self.history.range(first + 1..);
            let later = later.flat_map(Moment::all_problems);
            let later: Vec<_> = later.chain(&*problems).chain(hidden).collect();
            // It was over before it was sure that it does not come back.
            let over = self.history.get(first + 1).map_or(at, |next| next.now.at);
            for p in then.all_problems().filter(|p| p.is_told && !p.is_part) {
                if later.iter().any(|later| later.topic == p.topic) {
                    continue;
                }
                let goes_on = with_numbers().filter(|(_, now)| {
                    now.word().is_trouble() && now.since <= over && is_known_better(p, now)
                });
                let goes_on: Vec<_> = goes_on.collect();
                let has_it = |place: &Place| {
                    let mut places = goes_on.iter().map(|(_, now)| now.place());
                    places.any(|now| place.contains(now))
                };
                let parts = then.problems.iter().filter(|part| part.is_part);
                let mut parts = parts.filter(|part| is_known_better(p, part));
                let is_still_common = parts.all(|part| has_it(part.place()));
                if goes_on.is_empty() || !is_still_common {
                    let nodes = goes_on.iter().filter_map(|(_, now)| now.place().node());
                    let nodes: Vec<_> = nodes.collect::<BTreeSet<_>>().into_iter().collect();
                    let except = match nodes[..] {
                        [] => String::new(),
                        [_] | [_, _] => format!(", except on {}", nodes.join(" and ")),
                        _ => format!(", except on {} agents", nodes.len()),
                    };
                    let (word, time) = (p.word().text(), fmt::clock(over - p.since));
                    let text = format!("no longer {word}, after {time}{except}");
                    news.push((over, p.place().clone(), Word::Ok, Level::Info, text));
                }
                let left = goes_on.into_iter().filter(|(_, now)| !now.is_part);
                begun.extend(left.map(|(number, _)| (over, number)));
            }
        }
        for (at, number) in begun {
            let p = &mut problems[number];
            if std::mem::replace(&mut p.is_told, true) {
                continue;
            }
            let level = match p.word() {
                Word::Silent | Word::Late | Word::Waits | Word::Low => Level::Warn,
                _ => Level::Error,
            };
            news.push((at, p.place().clone(), p.word(), level, p.text.clone()));
        }
        for (at, place, word, level, text) in news {
            self.insert(Entry {
                number: 0,
                at,
                level,
                node: place.node().map(String::from),
                is_watch: false,
                thread: place.thread(),
                text,
                noticed: Some(word),
                about: None,
            });
        }
    }

    /// Add a line that somebody has written.
    pub fn write(&mut self, line: Line, arrived: Instant) {
        self.add(line, arrived, false);
    }

    /// Add one of the program with the view, if the leader is another one.
    pub fn write_of_watch(&mut self, line: Line, now: Instant) {
        self.add(line, now, true);
    }

    fn add(&mut self, line: Line, arrived: Instant, is_watch: bool) {
        let age = (line.age_ms as f64 / 1_000.0).min(OLDEST);
        let at = seconds(self.zero, arrived) - age;
        let node = line.node.map(|node| printable(&node).into_owned());
        let own = || (!self.about.on_agents).then(|| THIS_MACHINE.to_string());
        // One row for each line, also if a program has written several at once.
        let parts: Vec<_> = line.text.lines().map(str::trim).collect();
        let text = printable(&parts.join("  ")).into_owned();
        self.insert(Entry {
            number: 0,
            at,
            level: line.level,
            node: node.or_else(own),
            is_watch,
            thread: line.thread,
            about: worker_in(&text),
            text,
            noticed: None,
        });
    }

    fn insert(&mut self, mut entry: Entry) {
        self.written += 1;
        entry.number = self.written;
        // What comes from elsewhere can be a little late.
        let later = self.log.iter().rev();
        let later = later.take_while(|other| other.at > entry.at).count();
        self.log.insert(self.log.len() - later, entry);
        if self.log.len() > LINES {
            self.make_room();
        }
    }

    /// Details go first, so that they do not push out what matters. For several lines
    /// at once, because this looks at all of them.
    fn make_room(&mut self) {
        let mut surplus = LINES / 10;
        self.log.retain(|line| {
            let goes = surplus > 0 && line.level > Level::Info;
            surplus -= usize::from(goes);
            !goes
        });
        self.log.drain(..surplus);
    }

    /// Changes with every line.
    pub fn written(&self) -> u64 {
        self.written
    }

    pub fn line(&self, number: u64) -> Option<&Entry> {
        self.log.iter().find(|entry| entry.number == number)
    }
}

/// Negative if `to` is earlier.
fn seconds(from: Instant, to: Instant) -> Secs {
    match to.checked_duration_since(from) {
        Some(since) => since.as_secs_f64(),
        None => -from.duration_since(to).as_secs_f64(),
    }
}

/// The worker that a message of the engine is about.
fn worker_in(text: &str) -> Option<Role> {
    let names = ["worker=", "core_id="];
    names.into_iter().find_map(|name| {
        let rest = &text[text.find(name)? + name.len()..];
        let end = rest.find(|c: char| !c.is_ascii_digit());
        rest[..end.unwrap_or(rest.len())]
            .parse()
            .ok()
            .map(Role::Worker)
    })
}

/// The one in the middle of these values.
pub fn median(values: impl Iterator<Item = f64>) -> Option<f64> {
    let mut values: Vec<f64> = values.collect();
    values.sort_by(f64::total_cmp);
    (!values.is_empty()).then(|| values[values.len() / 2])
}
