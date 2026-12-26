//! What a leader tells those who watch its test.
//!
//! [`Live`] keeps what happened from the beginning of a test to its end, so that
//! somebody who begins to watch because something went wrong can see how that began.
//! The coordinator adds what it learns with each heartbeat, and whoever watches asks for
//! what is new. Agents only say more than they do anyway while somebody does.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use netanvil_metrics::{summarize, LatencyHistograms};
use netanvil_proto::cluster::{
    heartbeats_per_interval, Details, DetailsRequest, Load, WindowReport,
};
use netanvil_proto::history::History;
use netanvil_proto::log::{Level, Line, Log};
use netanvil_proto::watch::{
    latencies, rounded, About, AboutNode, Control, Figures, InFlight, Measured, Needs, Node, Phase,
    Quantiles, Role, Signals, Snapshot, State, Thread,
};
use netanvil_types::{
    ControllerView, Counts, MetricsSummary, NodeId, RateConfig, TestConfig, REQUEST_FAILED,
};
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use utoipa::IntoParams;

use crate::coordinator::NodeOutcome;
use crate::test_info::{TestId, TestInfo};

/// What somebody who watches a test has already, and what they want.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, IntoParams)]
#[serde(default)]
#[into_params(parameter_in = Query)]
pub struct Question {
    /// The number of the latest snapshot, 0 for none.
    pub after: u64,
    /// The number of the description.
    pub about: u64,
    /// The number of the latest line of the log. Missing if nobody wants to read it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lines_after: Option<u64>,
    /// The agent of which all threads are wanted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Somebody looks at one of these threads, and wants to know who uses its CPUs.
    pub closely: bool,
}

impl Question {
    /// Ask for what comes after this.
    pub fn advance(&mut self, news: &News) {
        if let Some((number, _)) = &news.about {
            self.about = *number;
        }
        if let Some(last) = news.snapshots.last() {
            self.after = last.number;
        }
        if let (Some(after), Some(last)) = (&mut self.lines_after, news.lines.last()) {
            *after = last.number;
        }
    }

    /// Whether this thread is a part of the answer.
    fn shows(&self, node: &Node, thread: &Thread) -> bool {
        self.agent.as_ref() == Some(&node.name) || thread.cause.is_some()
    }
}

/// What a leader answers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Answer {
    /// Of the leader, for a program that does not understand the rest.
    pub release: String,
    /// Which test this is, and how it has ended if it has.
    pub info: TestInfo,
    /// Whether whoever asks may change this test.
    pub may_change: bool,
    pub news: News,
}

/// What is new about a test.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct News {
    /// The description and its number, if that has changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<(u64, About)>,
    /// Oldest first. Only the agent that was asked for has all of its threads, the
    /// others have those in trouble.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub snapshots: Vec<Snapshot>,
    /// How old the last one of these is.
    #[serde(default)]
    pub age_ms: u64,
    /// What the controller does now. That can be later than the latest snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<Control>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<f64>,
    /// Of the leader and, while somebody watches, of the agents.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lines: Vec<Line>,
    /// Not everything has fit into this answer, so ask again at once.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub more: bool,
}

/// Stands for a text that can say what a test sends.
const HIDDEN: &str = "[hidden: this is not your test]";

impl News {
    /// Hide what can say what the test sends, for somebody who may not control it.
    ///
    /// With a plugin, that is every line and every error: it can print anything, and errors
    /// can quote its code. Without one, it is only the messages of failed requests, and what
    /// the lower levels of the log have, at which libraries tell what they do. Everything
    /// else is about machines and figures.
    pub(crate) fn hide_content(&mut self, has_plugin: bool) {
        for line in &mut self.lines {
            if has_plugin || line.level > Level::Info {
                line.text = HIDDEN.into();
            } else if let Some(at) = line.text.find(REQUEST_FAILED) {
                line.text.replace_range(at + REQUEST_FAILED.len().., HIDDEN);
            }
        }
        if has_plugin {
            let nodes = self.snapshots.iter_mut().flat_map(|now| &mut now.nodes);
            let errors = nodes.filter_map(|node| node.error.as_mut());
            errors.for_each(|error| *error = HIDDEN.into());
        }
    }
}

/// Snapshots of a test that are kept. With 24 agents, they take 3 MB, and up to 12 MB if
/// some of the threads are always in trouble.
const MOMENTS: usize = 300;
/// The latest ones have all threads, for somebody who misses a few.
const WITH_THREADS: usize = 4;
/// What an agent has said about its threads is news for so many heartbeats. It looks at
/// whole seconds, so one answer can come just before there is something new. If nobody
/// watches any more, there are no such answers, and nobody knows how the threads are.
const THREADS_ARE_NEWS: u32 = 2;
/// For the same reason, its figures are news if it is asked again within so long.
const FIGURES_ARE_NEWS: Duration = Duration::from_millis(2_500);
/// Changes of its share that are kept. A report is about a few seconds.
const CHANGES: usize = 100;
/// Tests that are over, but still watched. More than one if the next one ends at once.
const EARLIER: usize = 4;
/// Whoever has not asked for that long does not watch any more.
const INTEREST: Duration = Duration::from_secs(10);
/// Agents that get ready or come to an end are asked much more often than that.
const DETAILS_INTERVAL: Duration = Duration::from_millis(700);
/// About how many bytes of snapshots and of lines go into one answer, so that the
/// leader does nothing else for a few milliseconds at most.
const SNAPSHOT_BYTES: usize = 384 * 1024;
const LINE_BYTES: usize = 128 * 1024;
/// Characters of an error of an agent. They are in every snapshot.
const LONGEST_ERROR: usize = 2_000;

/// Everything about the running test, or the last one, for whoever watches.
///
/// A leader daemon adds to it on the thread of its tests while its API reads it on another
/// one. Both only copy what they need, so nobody waits for long.
#[derive(Clone)]
pub struct Live(Arc<Mutex<Inner>>);

struct Inner {
    /// Of this process.
    log: Arc<Log>,
    test: Option<Test>,
    /// Those before, until everybody who watches them knows how they ended.
    earlier: Vec<Test>,
}

struct Test {
    id: TestId,
    /// Increases when it changes.
    about: (u64, About),
    rate: RateConfig,
    warmup: Duration,
    needs: Needs,
    /// `Warmup` is part of `Running`.
    phase: Phase,
    /// When it began to send.
    began: Option<Instant>,
    history: History<Snapshot>,
    /// When the latest snapshot was taken.
    taken: Instant,
    control: Option<Control>,
    held: Option<f64>,
    /// Response and service time of the whole test, from the latest reports.
    latencies: [Quantiles; 2],
    /// The last line of the log before this test, and of this test if that is over.
    before: u64,
    last_line: Option<u64>,
    /// When somebody asked the last time.
    asked: Option<Instant>,
    agents: HashMap<String, Agent>,
}

/// What is needed of an agent for its next figures.
#[derive(Default)]
struct Agent {
    report: Option<Arc<WindowReport>>,
    /// When the leader asked for its latest report.
    asked: Option<Instant>,
    /// When it asked for the latest one that had something new.
    told: Option<Instant>,
    share: Share,
    figures: Figures,
    signals: Signals,
    threads: Vec<Thread>,
    /// How many heartbeats ago it told about them.
    threads_age: u32,
    /// The latest line of its log that is in that of the leader.
    line: Option<u64>,
    /// When it was asked for details the last time.
    detailed: Option<Instant>,
    /// When somebody looked at one of its threads the last time.
    closely: Option<Instant>,
}

/// The rate at which an agent was told to send: from when, as time of the test.
#[derive(Default)]
struct Share(VecDeque<(f64, f64)>);

impl Share {
    fn change(&mut self, at: f64, rate: f64) {
        if self.0.back().is_some_and(|(_, last)| *last == rate) {
            return;
        }
        if self.0.len() == CHANGES {
            self.0.pop_front();
        }
        self.0.push_back((at, rate));
    }

    /// On average between two times, if that is known.
    fn mean(&self, begin: f64, end: f64) -> Option<f64> {
        let since = self.0.front()?.0;
        if !end.is_finite() || !(since..end).contains(&begin) {
            return None;
        }
        let next = self.0.iter().skip(1).map(|(at, _)| *at);
        let next = next.chain([f64::INFINITY]);
        let requests = self.0.iter().zip(next).map(|((from, rate), to)| {
            let secs = to.min(end) - from.max(begin);
            rate * secs.max(0.0)
        });
        Some(rounded(requests.sum::<f64>() / (end - begin)))
    }
}

/// An agent as the coordinator knows it.
pub(crate) struct Seen<'a> {
    pub id: &'a NodeId,
    pub address: &'a str,
    pub state: State,
    pub error: Option<&'a str>,
    /// What it said about its machine.
    pub notes: &'a [String],
    /// When it answered the last time.
    pub answered: Instant,
    pub report: Option<&'a Arc<WindowReport>>,
}

/// What an agent did between two of its reports.
struct Window {
    length: Duration,
    figures: Figures,
    histograms: LatencyHistograms,
}

/// What all agents have told since the last heartbeat.
#[derive(Default)]
struct Told {
    histograms: Option<LatencyHistograms>,
    /// The longest time that one of them has told about.
    length: Duration,
    /// The end of the latest second that one of them has told about.
    end: f64,
}

fn is_recent(time: Option<Instant>, limit: Duration) -> bool {
    time.is_some_and(|time| time.elapsed() < limit)
}

impl Live {
    /// `log` is what this process says. What agents say is added to it.
    pub fn new(log: Arc<Log>) -> Self {
        Self(Arc::new(Mutex::new(Inner {
            log,
            test: None,
            earlier: Vec::new(),
        })))
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn with_test<T>(&self, change: impl FnOnce(&mut Test, &Log) -> T) -> Option<T> {
        let inner = &mut *self.lock();
        inner.test.as_mut().map(|test| change(test, &inner.log))
    }

    /// A test is about to run. What is known about the last one is forgotten, once whoever
    /// watches it knows its end. `has_name` says whether anybody knows it by its ID.
    pub(crate) fn begin(&self, id: &TestId, has_name: bool, config: &TestConfig) {
        let mut inner = self.lock();
        let last_line = inner.log.last();
        if let Some(test) = inner.test.take() {
            let last_line = Some(last_line);
            inner.earlier.push(Test { last_line, ..test });
        }
        inner.forget_earlier();
        let mut about = About::new(config, has_name.then(|| id.0.clone()), true);
        let heartbeats = heartbeats_per_interval(config.control_interval);
        about.interval = about.interval.map(|secs| secs / f64::from(heartbeats));
        inner.test = Some(Test {
            id: id.clone(),
            about: (1, about),
            rate: config.rate.clone(),
            warmup: config.warmup.unwrap_or_default(),
            needs: Needs::of(config),
            phase: Phase::Preparing,
            began: None,
            history: History::new(MOMENTS),
            taken: Instant::now(),
            control: None,
            held: None,
            latencies: Default::default(),
            before: last_line,
            last_line: None,
            asked: None,
            agents: HashMap::new(),
        });
    }

    /// The agents are told to send.
    pub(crate) fn load_begins(&self, at: Instant) {
        self.with_test(|test, _| (test.phase, test.began) = (Phase::Running, Some(at)));
    }

    /// They only wait for their last requests.
    pub(crate) fn load_ends(&self) {
        self.with_test(|test, _| {
            // Otherwise it has never begun.
            if test.began.is_some() {
                test.phase = Phase::Draining;
            }
        });
    }

    /// What to ask an agent for, together with the report that it is asked for now.
    pub(crate) fn wants(&self, id: &NodeId) -> Option<DetailsRequest> {
        self.with_test(|test, _| {
            let is_watched = test.is_watched();
            let agent = test.agents.entry(id.0.clone()).or_default();
            agent.asked = Some(Instant::now());
            if !is_watched || is_recent(agent.detailed, DETAILS_INTERVAL) {
                return None;
            }
            agent.detailed = agent.asked;
            Some(DetailsRequest {
                lines_after: agent.line,
                closely: is_recent(agent.closely, INTEREST),
            })
        })?
    }

    /// What an agent has answered to that.
    pub(crate) fn take(&self, id: &NodeId, details: Details) {
        self.with_test(|test, log| {
            let agent = test.agents.entry(id.0.clone()).or_default();
            if let Some(first) = details.lines.first() {
                // Of the first ones, nobody knows whether there were others before.
                let after = agent.line.unwrap_or(first.number.saturating_sub(1));
                agent.line = Some(log.write_from(&id.0, after, details.lines));
            }
            if !details.threads.is_empty() {
                (agent.threads, agent.threads_age) = (details.threads, 0);
            }
        });
    }

    /// What the controller of the rate does now.
    pub(crate) fn set_control(&self, view: &ControllerView) {
        self.with_test(|test, _| {
            let (control, held) = Control::of(view, &test.rate);
            (test.control, test.held) = (Some(control), held);
        });
    }

    /// Every agent has a new share of the rate.
    pub(crate) fn share_out<'a>(&self, shares: impl Iterator<Item = (&'a NodeId, f64)>) {
        self.with_test(|test, _| {
            let at = test.time().as_secs_f64();
            for (id, rate) in shares {
                let agent = test.agents.entry(id.0.clone()).or_default();
                agent.share.change(at, rate);
            }
        });
    }

    /// How the agents are. With a heartbeat, there are new figures.
    pub(crate) fn tell(&self, agents: &[Seen<'_>], is_heartbeat: bool) {
        let mut inner = self.lock();
        inner.forget_earlier();
        if let Some(test) = &mut inner.test {
            test.tell(agents, is_heartbeat);
        }
    }

    /// The test is over, in whatever way, with these results. It can still be looked at
    /// until the next one begins, and a little longer by whoever does so then.
    pub(crate) fn end(&self, results: &[NodeOutcome]) {
        self.with_test(|test, _| test.end(results));
    }

    /// What is new about this test. Nothing if it is not known any more.
    pub(crate) fn look(&self, id: &TestId, question: &Question) -> News {
        let inner = &mut *self.lock();
        let mut known = inner.test.iter_mut().chain(&mut inner.earlier);
        let test = known.find(|test| test.id == *id);
        test.map_or(News::default(), |test| test.look(&inner.log, question))
    }

    /// About how large the answer to this question is. It is small for somebody who asks
    /// all the time.
    pub(crate) fn bytes_of_news(&self, id: &TestId, question: &Question) -> usize {
        let inner = &*self.lock();
        let mut known = inner.test.iter().chain(&inner.earlier);
        let test = known.find(|test| test.id == *id);
        test.map_or(0, |test| test.bytes_of_news(&inner.log, question))
    }
}

impl Inner {
    /// Tests that are over, and that nobody looks at.
    fn forget_earlier(&mut self) {
        self.earlier.retain(Test::is_watched);
        let too_many = self.earlier.len().saturating_sub(EARLIER);
        self.earlier.drain(..too_many);
    }
}

impl Test {
    fn is_watched(&self) -> bool {
        is_recent(self.asked, INTEREST)
    }

    /// How long it has been sending.
    fn time(&self) -> Duration {
        self.began.map_or(Duration::ZERO, |began| began.elapsed())
    }

    fn describe(&mut self, agents: &[Seen<'_>]) {
        let (number, about) = &mut self.about;
        for agent in agents {
            let known = about.nodes.get(&agent.id.0);
            if known.is_none_or(|known| known.notes != agent.notes) {
                let node = AboutNode {
                    address: agent.address.to_string(),
                    notes: agent.notes.to_vec(),
                };
                about.nodes.insert(agent.id.0.clone(), node);
                *number += 1;
            }
        }
    }

    fn tell(&mut self, agents: &[Seen<'_>], is_heartbeat: bool) {
        self.describe(agents);
        let phase_of = |phase| match phase {
            Phase::Warmup => Phase::Running,
            phase => phase,
        };
        let last = self.history.back();
        let last_phase = last.map(|last| phase_of(last.phase));
        if !is_heartbeat && last_phase == Some(self.phase) {
            let states = |last: &Snapshot| {
                let known = last
                    .nodes
                    .iter()
                    .map(|n| (&*n.name, n.state, n.error.as_deref()));
                known.eq(agents.iter().map(|a| (&*a.id.0, a.state, a.error)))
            };
            // While they send, that comes with the next figures.
            if self.phase == Phase::Running || last.is_some_and(states) {
                return;
            }
        }
        let number = last.map_or(1, |last| last.number + 1);
        let told = is_heartbeat.then(|| self.take_in(agents));
        let at = self.time();
        let mut snapshot = Snapshot {
            number,
            at: at.as_secs_f64(),
            phase: match self.phase {
                Phase::Running if at < self.warmup => Phase::Warmup,
                phase => phase,
            },
            held: self.held,
            control: self.control.clone(),
            nodes: agents
                .iter()
                .map(|agent| self.node(agent, is_heartbeat && self.is_silent(agent)))
                .collect(),
            ..Default::default()
        };
        if let Some(told) = told {
            self.measure(&mut snapshot, told);
            let agents = self.agents.values_mut();
            agents.for_each(|agent| agent.threads_age = agent.threads_age.saturating_add(1));
        }
        // Such a moment has nothing that is not in the next one.
        let is_replaced = match last_phase {
            Some(Phase::Draining) => self.phase == Phase::Draining,
            last => last == Some(Phase::Preparing),
        };
        if is_replaced {
            self.history.pop();
        }
        self.history.push(snapshot, trouble);
        self.taken = Instant::now();
        if let Some(earlier) = self.history.iter_mut().rev().nth(WITH_THREADS) {
            earlier.forget_threads();
        }
    }

    /// Add a last moment, with what is left to say.
    fn end(&mut self, results: &[NodeOutcome]) {
        self.phase = Phase::Finished;
        let last = self.history.back();
        let number = last.map_or(1, |last| last.number + 1);
        let mut nodes = last.map_or(Vec::new(), |last| last.nodes.clone());
        for node in &mut nodes {
            if !matches!(node.state, State::Lost | State::Failed) {
                node.state = State::Finished;
            }
            node.threads = node.threads.iter().map(at_rest).collect();
            node.busy.fill(None);
            node.signals = Signals::default();
            let result = results.iter().find(|result| result.id.0 == node.name);
            node.figures = result.map_or(Figures::default(), |node| {
                let result = &node.result;
                Figures::of_result(&result.tally.counts, result.saturation.backpressure_drops)
            });
        }
        let parts: Vec<_> = nodes.iter().map(|node| &node.figures).collect();
        let nothing = Quantiles::default();
        let figures = Figures::sum(&parts, nothing, nothing);
        if last.is_some_and(|last| last.phase == Phase::Preparing) {
            self.history.pop();
        }
        let end = Snapshot {
            number,
            at: self.time().as_secs_f64(),
            phase: self.phase,
            held: self.held,
            control: self.control.clone(),
            figures,
            nodes,
            ..Default::default()
        };
        self.history.push(end, trouble);
        self.taken = Instant::now();
    }

    /// Whether nobody knows what an agent did since the last heartbeat, although it should
    /// send.
    fn is_silent(&self, seen: &Seen<'_>) -> bool {
        if seen.state != State::Running {
            return false;
        }
        let known = self.agents.get(&seen.id.0);
        let is_nonsense = known.is_some_and(|a| a.report.is_some() && a.figures.done.is_none());
        // From question to question, because the leader may have waited for another agent.
        let asked = known.and_then(|agent| agent.asked);
        let told = known.and_then(|agent| agent.told).max(self.began);
        let since = asked
            .zip(told)
            .map(|(asked, told)| asked.saturating_duration_since(told));
        let is_news = since.is_none_or(|since| since < FIGURES_ARE_NEWS);
        seen.answered < self.taken || is_nonsense || !is_news
    }

    /// An agent without its figures.
    fn node(&self, seen: &Seen<'_>, is_silent: bool) -> Node {
        let known = self.agents.get(&seen.id.0);
        let state = if is_silent { State::Silent } else { seen.state };
        let is_news = state == State::Running
            && known.is_some_and(|agent| agent.threads_age < THREADS_ARE_NEWS);
        let threads = known.map_or(&[][..], |agent| &agent.threads).iter();
        let threads = threads.map(|thread| match is_news {
            true => thread.clone(),
            false => at_rest(thread),
        });
        let threads: Vec<_> = threads.collect();
        let workers = threads.iter().filter(|thread| thread.role != Role::Timer);
        let busy = workers.map(|worker| Some((worker.time?.works * 100.0) as u8));
        let last_word = match state {
            State::Running | State::Draining | State::Lost => Some(seen.answered),
            // It can have answered since then, but nothing new.
            State::Silent => known.and_then(|agent| agent.told).or(self.began),
            _ => None,
        };
        Node {
            name: seen.id.0.clone(),
            state,
            age: last_word.map(|time| rounded(time.elapsed().as_secs_f64())),
            error: seen.error.map(in_brief),
            busy: busy.collect(),
            threads,
            ..Default::default()
        }
    }

    /// Take in the latest reports.
    fn take_in(&mut self, agents: &[Seen<'_>]) -> Told {
        let mut told = Told::default();
        let now = self.time().as_secs_f64();
        for seen in agents {
            let Some(report) = seen.report else { continue };
            // Nobody knows more than what has happened.
            told.end = told.end.max(report.elapsed_secs.min(now));
            let agent = self.agents.entry(seen.id.0.clone()).or_default();
            let Some(window) = agent.advance(report, self.needs) else {
                continue;
            };
            told.length = told.length.max(window.length);
            match &mut told.histograms {
                Some(all) => all.merge(&window.histograms),
                None => told.histograms = Some(window.histograms),
            }
        }
        told
    }

    /// Add what the agents did.
    fn measure(&mut self, snapshot: &mut Snapshot, told: Told) {
        if let Some(all) = told.histograms {
            self.latencies = latencies(&summarize(&Counts::default(), &all, told.length));
        }
        let before = self.history.back().map_or(0.0, |last| last.interval);
        snapshot.interval = match told.length.is_zero() {
            true => before,
            false => told.length.as_secs_f64(),
        };
        snapshot.lag = rounded((snapshot.at - told.end).max(0.0));
        let begin = (told.end - snapshot.interval).max(0.0);
        for node in &mut snapshot.nodes {
            let Some(agent) = self.agents.get(&node.name) else {
                continue;
            };
            if node.state == State::Running {
                node.figures = agent.figures.clone();
                node.signals = agent.signals.clone();
            } else {
                node.figures = agent.figures.only_totals();
            }
            if matches!(node.state, State::Silent | State::Lost | State::Failed) {
                // Nobody else was told to send this as long as it was thought to do so.
                let asked = agent.share.mean(begin, told.end);
                node.figures.asked = asked.filter(|asked| *asked > 0.0);
            }
            let signals = &mut snapshot.signals;
            for signal in &node.signals.target {
                if !signals.target.contains(signal) {
                    signals.target.push(*signal);
                }
            }
            for signal in &node.signals.client {
                if !signals.client.contains(signal) {
                    signals.client.push(*signal);
                }
            }
        }
        let parts: Vec<_> = snapshot.nodes.iter().map(|node| &node.figures).collect();
        let [response, service] = self.latencies;
        let whole = Figures::sum(&parts, response, service);
        // The first reports do not come all at once.
        let is_new = |node: &Node| node.state == State::Running && node.figures.done.is_none();
        snapshot.figures = match snapshot.nodes.iter().any(is_new) {
            true => whole.only_totals(),
            false => whole,
        };
    }

    /// See [`Live::bytes_of_news`].
    fn bytes_of_news(&self, log: &Log, question: &Question) -> usize {
        let first = self.history.partition_point(|s| s.number <= question.after);
        let new = self.history.range(first..);
        let snapshots = new.map(|snapshot| bytes(snapshot, |n, t| question.shows(n, t)));
        let snapshots: usize = snapshots.sum();
        let snapshots = snapshots.min(SNAPSHOT_BYTES);
        let lines = question.lines_after;
        let lines = lines.map(|after| log.bytes_after_begin(self.before, after, LINE_BYTES));
        snapshots + lines.unwrap_or(0)
    }

    fn look(&mut self, log: &Log, question: &Question) -> News {
        let now = Instant::now();
        self.asked = Some(now);
        if let Some(name) = question.agent.as_ref().filter(|_| question.closely) {
            if let Some(agent) = self.agents.get_mut(name) {
                agent.closely = Some(now);
            }
        }
        let first = self.history.partition_point(|s| s.number <= question.after);
        let new = self.history.range(first..);
        let (count, mut room) = (new.len(), SNAPSHOT_BYTES);
        let snapshots = new.take_while(|snapshot| {
            let fits = room > 0;
            room = room.saturating_sub(bytes(snapshot, |_, _| true));
            fits
        });
        let snapshots = snapshots.map(|snapshot| {
            let mut snapshot = snapshot.clone();
            for node in &mut snapshot.nodes {
                let mut threads = std::mem::take(&mut node.threads);
                threads.retain(|thread| question.shows(node, thread));
                node.threads = threads;
            }
            snapshot
        });
        let snapshots: Vec<_> = snapshots.collect();
        let age = match (snapshots.last(), self.began) {
            // While it gets ready, there is only one.
            (Some(last), Some(began)) if last.phase != Phase::Preparing => {
                let at = Duration::try_from_secs_f64(last.at).unwrap_or_default();
                began.elapsed().saturating_sub(at)
            }
            _ => self.taken.elapsed(),
        };
        let lines = question.lines_after;
        let lines = lines.map(|after| log.after_begin(self.before, after, LINE_BYTES));
        let mut lines = lines.unwrap_or_default();
        let last_line = self.last_line.unwrap_or(log.last());
        let is_last = lines.last().is_none_or(|line| line.number >= last_line);
        lines.retain(|line| line.number <= last_line);
        let (number, about) = &self.about;
        News {
            about: (*number != question.about).then(|| (*number, about.clone())),
            more: snapshots.len() < count || !is_last,
            snapshots,
            age_ms: age.as_millis() as u64,
            control: self.control.clone(),
            held: self.held,
            lines,
        }
    }
}

/// About how many a snapshot takes as JSON with these threads of each agent.
fn bytes(snapshot: &Snapshot, is_shown: impl Fn(&Node, &Thread) -> bool) -> usize {
    let of_node = |node: &Node| {
        let shown = node.threads.iter().filter(|thread| is_shown(node, thread));
        let threads: usize = shown.map(|thread| 500 + bytes_of_texts(thread)).sum();
        500 + node.error.as_ref().map_or(0, String::len) + threads
    };
    let nodes: usize = snapshot.nodes.iter().map(of_node).sum();
    let control = snapshot.control.as_ref();
    let limits = control.map_or(0, |control| control.limits.len());
    let plan = control.and_then(|control| control.plan.as_ref());
    let steps = plan.map_or(0, |plan| plan.near.len());
    nodes + 500 * (1 + limits) + 25 * steps
}

/// An agent can put anything into these.
fn bytes_of_texts(thread: &Thread) -> usize {
    let others = thread.others.as_ref();
    let users = others.map_or(&[][..], |others| &others.users);
    let sibling = others.and_then(|others| others.sibling.as_ref());
    let users: usize = users.iter().map(|user| 30 + user.name.len()).sum();
    let cpus = thread.cpus.as_ref().map_or(0, String::len);
    cpus + users + sibling.map_or(0, |sibling| sibling.cpus.len())
}

/// An error can quote what a plugin or a server has said. All of it is in the result.
fn in_brief(error: &str) -> String {
    match error.char_indices().nth(LONGEST_ERROR) {
        Some((end, _)) => format!("{}…", &error[..end]),
        None => error.into(),
    }
}

/// A thread without what it did last, which is no news.
fn at_rest(thread: &Thread) -> Thread {
    Thread {
        role: thread.role,
        cpus: thread.cpus.clone(),
        time: None,
        others: None,
        silent: None,
        figures: Figures::default(),
        cause: None,
    }
}

/// Of several moments of which only one can be kept, it is that with the most trouble.
fn trouble(snapshot: &Snapshot) -> usize {
    let is_in_trouble = |node: &&Node| {
        matches!(node.state, State::Silent | State::Lost | State::Failed)
            || !node.signals.is_empty()
            || node.threads.iter().any(|thread| thread.cause.is_some())
    };
    snapshot.nodes.iter().filter(is_in_trouble).count()
}

impl Agent {
    /// Take in its latest report. Returns what is new in it, if something is.
    fn advance(&mut self, report: &Arc<WindowReport>, needs: Needs) -> Option<Window> {
        let nothing = Arc::default();
        let last = self.report.as_ref().unwrap_or(&nothing);
        if self.report.is_some() && report.seq <= last.seq {
            return None;
        }
        // Its totals never decrease, unless it is broken.
        let window = between(last, report, needs);
        let figures = window.as_ref().map(|window| window.figures.clone());
        self.figures = figures.unwrap_or_default();
        if self.figures.asked.is_none() && self.figures.done.is_some() {
            // An agent of an earlier release does not say what it had to send.
            self.figures.asked = self.share.mean(last.elapsed_secs, report.elapsed_secs);
        }
        if window.is_some() {
            self.told = self.asked;
        }
        self.report = Some(report.clone());
        self.signals = Signals::from(&report.saturation);
        window
    }
}

fn in_flight(report: &WindowReport) -> InFlight {
    InFlight {
        requests: report.in_flight,
        connections: report.saturation.connections,
    }
}

fn between(last: &WindowReport, now: &WindowReport, needs: Needs) -> Option<Window> {
    let counts = now.totals.since(last.totals)?;
    let histograms = now.histograms.since(&last.histograms)?;
    let nothing = Load::default();
    let before = last.load.as_ref().unwrap_or(&nothing);
    let load = now.load.as_ref();
    let secs = match load {
        Some(load) => load.secs - before.secs,
        None => now.elapsed_secs - last.elapsed_secs,
    };
    let length = Duration::try_from_secs_f64(secs).ok()?;
    let mut saturation = now.saturation.clone();
    match load {
        Some(load) => {
            let new = |now: u64, before: u64| now.saturating_sub(before);
            let mean = |now, before| new(now, before) / counts.requests.max(1);
            let delayed = new(load.delayed, before.delayed) as f64;
            let windows = usize::try_from(now.seq - last.seq).unwrap_or(usize::MAX);
            let longest = load.longest_delays_ns.iter().take(windows).max();
            saturation.backpressure_drops = new(load.dropped, before.dropped);
            saturation.delayed_request_ratio = delayed / counts.requests.max(1) as f64;
            saturation.timer_delay_mean_ns = mean(load.timer_delay_ns, before.timer_delay_ns);
            saturation.worker_delay_mean_ns = mean(load.worker_delay_ns, before.worker_delay_ns);
            saturation.task_delay_mean_ns = mean(load.task_delay_ns, before.task_delay_ns);
            saturation.scheduling_delay_max_ns = longest.copied().unwrap_or(0);
        }
        // An agent of an earlier release only says how the last second of it was.
        None => {
            let drops = saturation.backpressure_drops as f64 * secs;
            saturation.backpressure_drops = drops as u64;
        }
    }
    let window = MetricsSummary {
        in_flight: Some(now.in_flight),
        ..summarize(&counts, &histograms, length)
    };
    let figures = Figures::new(&Measured {
        length,
        due: load.map(|load| load.due - before.due),
        needs,
        counts,
        totals: now.measured,
        dropped_total: load.map_or(0, |load| load.dropped_measured),
        in_flight_before: Some(in_flight(last)),
        in_flight: Some(in_flight(now)),
        window: &window,
        saturation: &saturation,
    });
    Some(Window {
        length,
        figures,
        histograms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordinator::NodeStatus;
    use netanvil_proto::cluster::NodeResult;
    use netanvil_proto::cluster::Tally;
    use netanvil_proto::log::Level;
    use netanvil_proto::watch::{Cause, Kind, Time, User};
    use netanvil_types::{ClientSignal, ConnectionUse, SaturationInfo};

    fn id() -> TestId {
        TestId("t-1".into())
    }

    /// With the clock of these tests.
    fn new_log() -> Arc<Log> {
        Log::with_clock(100, || Instant::now().into_std()).into()
    }

    fn live() -> Live {
        let live = Live::new(new_log());
        begin(&live, "t-1");
        live
    }

    fn begin(live: &Live, id: &str) {
        let config = TestConfig {
            control_interval: Duration::from_secs(1),
            duration: Duration::from_secs(60),
            warmup: Some(Duration::from_secs(2)),
            ..Default::default()
        };
        live.begin(&TestId(id.into()), true, &config);
    }

    /// What an agent says at the end of a second in which it sent `n` requests, of which
    /// ten were late. All of them took `ms`.
    fn after(last: Option<&WindowReport>, n: u64, ms: u64) -> Arc<WindowReport> {
        let mut report = last.cloned().unwrap_or_default();
        report.seq += 1;
        report.elapsed_secs += 1.0;
        report.totals.requests += n;
        report.totals.rejected += 2;
        report.measured = report.totals;
        for histogram in [
            &mut report.histograms.response_time,
            &mut report.histograms.service_time,
        ] {
            histogram.record_n(ms * 1_000_000, n).unwrap();
        }
        report.in_flight = 5;
        let load = report.load.get_or_insert_default();
        load.secs += 1.0;
        load.due += n as f64 + 20.0;
        load.dropped += 20;
        load.dropped_measured += 20;
        load.delayed += 10;
        load.worker_delay_ns += n * 3_000_000;
        load.longest_delays_ns.insert(0, 1_000_000 * report.seq);
        Arc::new(report)
    }

    /// Name, state, error and latest report.
    type MadeUp = (NodeId, State, Option<String>, Option<Arc<WindowReport>>);

    struct Agents(Vec<MadeUp>, HashMap<String, Instant>);

    impl Agents {
        fn new(state: State) -> Self {
            let agent = |name: &str| (NodeId(name.into()), state, None, None);
            Self(vec![agent("one"), agent("two")], HashMap::new())
        }

        /// It does not answer any more. The last time was just before the latest snapshot.
        fn silence(&mut self, agent: usize) {
            let answered = Instant::now() - Duration::from_millis(1);
            self.1.insert(self.0[agent].0 .0.clone(), answered);
        }

        fn share_out(&self, live: &Live, rates: [f64; 2]) {
            live.share_out(self.0.iter().map(|agent| &agent.0).zip(rates));
        }

        fn enter(&mut self, state: State) {
            self.0.iter_mut().for_each(|agent| agent.1 = state);
        }

        fn report(&mut self, agent: usize, requests: u64, ms: u64) {
            let last = &mut self.0[agent].3;
            *last = Some(after(last.as_deref(), requests, ms));
        }

        fn seen(&self) -> Vec<Seen<'_>> {
            let mut seen = Vec::new();
            for (id, state, error, report) in &self.0 {
                seen.push(Seen {
                    id,
                    address: "host:9090",
                    state: *state,
                    error: error.as_deref(),
                    notes: &[],
                    answered: self.1.get(&id.0).copied().unwrap_or_else(Instant::now),
                    report: report.as_ref(),
                });
            }
            seen
        }

        fn tell(&self, live: &Live) {
            live.tell(&self.seen(), false);
        }

        fn ask(&self, live: &Live) {
            for (id, ..) in &self.0 {
                live.wants(id);
            }
        }

        fn heartbeat(&self, live: &Live) {
            self.ask(live);
            live.tell(&self.seen(), true);
        }
    }

    fn new(live: &Live, after: u64) -> Vec<Snapshot> {
        let question = Question {
            after,
            ..Default::default()
        };
        live.look(&id(), &question).snapshots
    }

    fn worker(n: u16) -> Thread {
        Thread {
            role: Role::Worker(n),
            cpus: Some(n.to_string()),
            time: Some(Time {
                works: 0.4,
                waits: 0.0,
            }),
            others: None,
            silent: None,
            figures: Figures::default(),
            cause: None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn whoever_comes_late_sees_the_whole_test() {
        let live = live();
        let news = live.look(&id(), &Question::default());
        let (number, about) = news.about.unwrap();
        assert_eq!((about.planned, about.on_agents), (Some(60.0), true));
        assert_eq!(news.snapshots, []);

        // While nothing is sent, only the latest state matters.
        let mut agents = Agents::new(State::Preparing);
        agents.tell(&live);
        agents.tell(&live);
        agents.0[0].1 = State::Running;
        agents.tell(&live);
        let snapshots = new(&live, 0);
        let states = |snapshot: &Snapshot| {
            let states = snapshot.nodes.iter().map(|node| node.state);
            (snapshot.number, snapshot.phase, states.collect::<Vec<_>>())
        };
        let half_ready = vec![State::Running, State::Preparing];
        assert_eq!(snapshots.len(), 1);
        assert_eq!(states(&snapshots[0]), (2, Phase::Preparing, half_ready));
        assert!(new(&live, 2).is_empty());
        let question = Question {
            after: 2,
            about: number,
            ..Default::default()
        };
        let news = live.look(&id(), &question);
        assert_ne!(news.about.unwrap().1.nodes["one"], AboutNode::default());

        // Somebody sees at once that it begins.
        agents.enter(State::Running);
        live.load_begins(Instant::now());
        agents.tell(&live);
        agents.tell(&live);
        for _ in 0..3 {
            tokio::time::advance(Duration::from_secs(1)).await;
            agents.report(0, 100, 10);
            agents.report(1, 300, 20);
            agents.heartbeat(&live);
        }
        live.load_ends();
        for state in [State::Draining, State::Finished] {
            agents.enter(state);
            agents.tell(&live);
            agents.tell(&live);
        }
        let snapshots = new(&live, 0);
        let phases: Vec<_> = snapshots.iter().map(|s| (s.at, s.phase)).collect();
        let expected = [
            (0.0, Phase::Warmup),
            (1.0, Phase::Warmup),
            (2.0, Phase::Running),
            (3.0, Phase::Running),
            (3.0, Phase::Draining),
        ];
        assert_eq!(phases, expected);
        assert_eq!(snapshots[4].nodes[0].state, State::Finished);
        // Nothing twice.
        let numbers: Vec<_> = snapshots.iter().map(|s| s.number).collect();
        assert!(numbers.is_sorted_by(|a, b| a < b), "{numbers:?}");
        assert_eq!(new(&live, numbers[3]), snapshots[4..]);

        // The next test begins with nothing.
        begin(&live, "t-2");
        let news = live.look(&TestId("t-2".into()), &Question::default());
        assert!(news.about.is_some() && news.snapshots.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn requests_without_a_connection_are_not_the_targets() {
        let live = Live::new(new_log());
        let config = TestConfig {
            targets: vec!["http://target/".into()],
            ..Default::default()
        };
        live.begin(&id(), true, &config);
        let mut agents = Agents::new(State::Running);
        live.load_begins(Instant::now());
        let mut is_over = |waits: [u64; 2]| {
            for (agent, waiting) in waits.into_iter().enumerate() {
                agents.report(agent, 100, 10);
                let report = Arc::make_mut(agents.0[agent].3.as_mut().unwrap());
                report.saturation.connections = Some(ConnectionUse {
                    open: 5 - waiting,
                    waiting,
                    at_file_limit: waiting == 3,
                    has_streams: false,
                });
            }
            agents.heartbeat(&live);
            new(&live, 0).pop().unwrap()
        };
        tokio::time::advance(Duration::from_secs(1)).await;
        is_over([1, 0]);
        tokio::time::advance(Duration::from_secs(1)).await;
        let now = is_over([1, 3]);
        // Five are in flight at each of them.
        let known = |f: &Figures| (f.in_flight, f.waiting, f.busy_connections);
        assert_eq!(known(&now.nodes[0].figures), (Some(5), Some(1), Some(4)));
        // None waited before.
        assert_eq!(known(&now.nodes[1].figures), (Some(5), Some(3), None));
        assert_eq!(known(&now.figures), (Some(10), Some(4), None));
        let lack_files = |f: &Figures| f.too_few_files;
        assert!(lack_files(&now.nodes[1].figures) && !lack_files(&now.figures));
        // Three of the requests that began in this second are not sent.
        let sent = now.nodes.iter().map(|node| node.figures.sent);
        assert_eq!(sent.collect::<Vec<_>>(), [Some(100.0), Some(97.0)]);
    }

    /// Another test can begin in the same moment, before anybody has asked again.
    #[tokio::test(start_paused = true)]
    async fn whoever_watches_a_test_sees_its_end() {
        let live = Live::new(new_log());
        let say = |text: &str| live.lock().log.write(Level::Info, None, text.into());
        let look = |id: &str, after| {
            let question = Question {
                after,
                lines_after: Some(0),
                ..Default::default()
            };
            let news = live.look(&TestId(id.into()), &question);
            let texts = news.lines.iter().map(|line| line.text.clone());
            (texts.collect::<Vec<_>>(), news)
        };
        begin(&live, "a");
        let mut agents = Agents::new(State::Running);
        live.load_begins(Instant::now());
        agents.report(0, 100, 10);
        agents.report(1, 100, 10);
        agents.heartbeat(&live);
        say("of a");
        let (_, news) = look("a", 0);
        let seen = news.snapshots.last().unwrap().number;
        // Until it is asked again, a lot happens. Nobody has seen the second test.
        agents.report(0, 100, 10);
        agents.report(1, 100, 10);
        agents.heartbeat(&live);
        live.load_ends();
        live.end(&[]);
        say("the last of a");
        for id in ["b", "c"] {
            begin(&live, id);
            say(&format!("of {id}"));
        }
        let (lines, news) = look("a", seen);
        let phases: Vec<_> = news.snapshots.iter().map(|now| now.phase).collect();
        assert_eq!(phases, [Phase::Warmup, Phase::Finished]);
        assert_eq!(
            (lines, news.more),
            (vec!["of a".into(), "the last of a".into()], false)
        );
        assert_eq!(look("b", 0).1, News::default());
        assert_eq!(look("c", 0).0, ["of c"]);

        // It is there for whoever looks at it, and not for longer.
        let mut agents = Agents::new(State::Preparing);
        for _ in 0..3 {
            tokio::time::advance(INTEREST * 2 / 3).await;
            agents.tell(&live);
            assert_eq!(look("a", 0).1.snapshots.len(), 3);
        }
        tokio::time::advance(INTEREST).await;
        agents.enter(State::Running);
        agents.tell(&live);
        assert_eq!(look("a", 0).1, News::default());
        // Whoever submits many tests must not fill the memory.
        for id in 0..20 {
            begin(&live, &id.to_string());
            look(&id.to_string(), 0);
        }
        assert_eq!(live.lock().earlier.len(), EARLIER);
        assert_eq!(live.lock().earlier[0].id.0, "15");
    }

    /// Otherwise all would look fine until it counts as lost.
    #[tokio::test(start_paused = true)]
    async fn nobody_knows_what_a_silent_agent_does() {
        let live = live();
        let mut agents = Agents::new(State::Running);
        live.load_begins(Instant::now());
        agents.share_out(&live, [120.0, 320.0]);
        let second = || tokio::time::advance(Duration::from_secs(1));
        let rates = |f: &Figures| (f.asked, f.sent, f.done);
        let latest = || new(&live, 0).pop().unwrap();
        second().await;
        agents.report(0, 100, 10);
        agents.report(1, 300, 20);
        agents.heartbeat(&live);
        let all = (Some(440.0), Some(410.0), Some(400.0));
        assert_eq!(rates(&latest().figures), all);

        agents.silence(1);
        second().await;
        agents.report(0, 100, 10);
        agents.heartbeat(&live);
        // It was asked to send this, and nobody knows whether it has.
        let now = latest();
        let [one, two] = &now.nodes[..] else {
            panic!("{now:?}");
        };
        assert_eq!([one.state, two.state], [State::Running, State::Silent]);
        assert_eq!((one.age, two.age), (Some(0.0), Some(1.0)));
        assert_eq!(rates(&two.figures), (Some(320.0), None, None));
        let without = (Some(440.0), Some(100.0), Some(100.0));
        assert_eq!(rates(&now.figures), without);
        assert_eq!(now.figures.response.p50.map(f64::round), Some(10.0));
        // What it has done before is part of the whole.
        assert_eq!(now.figures.failed(Kind::Dropped).unwrap().total, 60);

        // Half a second later the other one gets its share.
        tokio::time::advance(Duration::from_millis(500)).await;
        agents.share_out(&live, [440.0, 0.0]);
        tokio::time::advance(Duration::from_millis(500)).await;
        agents.0[1].1 = State::Lost;
        agents.report(0, 100, 10);
        agents.heartbeat(&live);
        let now = latest();
        assert_eq!(rates(&now.nodes[1].figures), (Some(160.0), None, None));
        assert_eq!(rates(&now.figures), (Some(280.0), Some(100.0), Some(100.0)));
        second().await;
        agents.report(0, 420, 10);
        agents.heartbeat(&live);
        let now = latest();
        assert_eq!(rates(&now.nodes[1].figures), (None, None, None));
        assert_eq!(rates(&now.figures), (Some(440.0), Some(420.0), Some(420.0)));

        // It is back.
        agents.1.clear();
        agents.0[1].1 = State::Running;
        second().await;
        agents.report(0, 100, 10);
        agents.report(1, 300, 20);
        agents.heartbeat(&live);
        assert_eq!(latest().nodes[1].state, State::Running);
        assert_eq!(latest().figures.done, Some(400.0));
    }

    /// An agent can answer without having anything to say.
    #[tokio::test(start_paused = true)]
    async fn old_news_are_no_news() {
        let live = live();
        let mut agents = Agents::new(State::Running);
        live.load_begins(Instant::now());
        let mut states = Vec::new();
        for second in 1..=6 {
            tokio::time::advance(Duration::from_secs(1)).await;
            agents.report(0, 100, 10);
            if second == 1 || second == 6 {
                agents.report(1, 100, 10);
            }
            agents.heartbeat(&live);
            let now = new(&live, 0).pop().unwrap();
            let two = &now.nodes[1];
            states.push((two.state, two.age, now.figures.done));
        }
        let known = |age, done| (State::Running, Some(age), Some(done));
        let silent = |age| (State::Silent, Some(age), Some(100.0));
        // Its seconds do not end when it is asked, so nothing new may come once or twice.
        let expected = [
            known(0.0, 200.0),
            known(0.0, 200.0),
            known(0.0, 200.0),
            silent(3.0),
            silent(4.0),
            known(0.0, 200.0),
        ];
        assert_eq!(states, expected);
    }

    /// The leader waits a second for its answer, and another one when it sends the rates.
    #[tokio::test(start_paused = true)]
    async fn a_silent_agent_does_not_make_the_others_silent() {
        let live = live();
        let mut agents = Agents::new(State::Running);
        live.load_begins(Instant::now());
        let mut states = Vec::new();
        for has_news in [true, false, true, false, false] {
            let is_first = states.is_empty();
            if states.len() < 2 {
                tokio::time::advance(Duration::from_secs(1)).await;
            }
            agents.ask(&live);
            if has_news {
                agents.report(0, 100, 10);
            }
            if is_first {
                agents.report(1, 100, 10);
            } else {
                tokio::time::advance(Duration::from_secs(2)).await;
            }
            live.tell(&agents.seen(), true);
            if is_first {
                agents.silence(1);
            }
            let now = new(&live, 0).pop().unwrap();
            states.push([0, 1].map(|n| (now.nodes[n].state, now.nodes[n].age.unwrap())));
        }
        let expected = [
            [(State::Running, 0.0), (State::Running, 0.0)],
            [(State::Running, 0.0), (State::Silent, 3.0)],
            [(State::Running, 0.0), (State::Silent, 5.0)],
            [(State::Running, 0.0), (State::Silent, 7.0)],
            // Now it should have something new.
            [(State::Silent, 6.0), (State::Silent, 9.0)],
        ];
        assert_eq!(states, expected);
    }

    /// The first who has told something is not the whole test.
    #[tokio::test(start_paused = true)]
    async fn a_whole_is_not_known_before_all_its_parts() {
        let live = live();
        let mut agents = Agents::new(State::Running);
        live.load_begins(Instant::now());
        agents.share_out(&live, [120.0, 120.0]);
        let mut seen = Vec::new();
        for second in 1..=3 {
            tokio::time::advance(Duration::from_secs(1)).await;
            agents.report(0, 100, 10);
            if second == 2 {
                agents.report(1, 100, 10);
            }
            agents.heartbeat(&live);
            let now = new(&live, 0).pop().unwrap();
            let of_one = now.nodes[0].figures.done;
            let failed = now.figures.failed(Kind::Rejected).unwrap().total;
            seen.push((of_one, now.figures.done, now.figures.asked, failed));
        }
        let expected = [
            (Some(100.0), None, None, 2),
            (Some(100.0), Some(200.0), Some(240.0), 6),
            (Some(100.0), Some(200.0), Some(240.0), 8),
        ];
        assert_eq!(seen, expected);
    }

    #[test]
    fn a_share_is_the_mean_of_what_was_asked_for() {
        let mut share = Share::default();
        assert_eq!(share.mean(0.0, 1.0), None);
        for (at, rate) in [(0.5, 100.0), (1.0, 100.0), (2.5, 300.0), (4.0, 0.0)] {
            share.change(at, rate);
        }
        assert_eq!(share.0.len(), 3);
        // Nobody knows what it was before.
        assert_eq!(share.mean(0.0, 1.0), None);
        assert_eq!(share.mean(1.0, 2.0), Some(100.0));
        assert_eq!(share.mean(2.0, 3.0), Some(200.0));
        assert_eq!(share.mean(2.0, 6.0), Some(125.0));
        assert_eq!(share.mean(5.0, 6.0), Some(0.0));
        for (begin, end) in [
            (2.0, 2.0),
            (3.0, 2.0),
            (f64::NAN, 2.0),
            (1.0, f64::INFINITY),
        ] {
            assert_eq!(share.mean(begin, end), None);
        }
        for n in 0..1_000 {
            share.change(10.0 + f64::from(n), f64::from(n));
        }
        assert_eq!(share.0.len(), CHANGES);
        assert_eq!(share.mean(1_008.0, 1_010.0), Some(998.5));
    }

    /// Also a day later, and with the numbers of the result.
    #[tokio::test(start_paused = true)]
    async fn whoever_comes_after_the_test_sees_how_it_was() {
        let live = live();
        let mut agents = Agents::new(State::Running);
        live.load_begins(Instant::now());
        let details = Details {
            threads: vec![worker(0)],
            lines: Vec::new(),
        };
        live.take(&NodeId("one".into()), details);
        for _ in 0..3 {
            tokio::time::advance(Duration::from_secs(1)).await;
            agents.report(0, 100, 10);
            agents.report(1, 100, 10);
            agents.heartbeat(&live);
        }
        agents.0[1].1 = State::Lost;
        agents.0[1].2 = Some("no answer for 5s".into());
        live.load_ends();
        agents.tell(&live);
        tokio::time::advance(Duration::from_secs(2)).await;
        let result = |name: &str, rejected, backpressure_drops| NodeOutcome {
            id: NodeId(name.into()),
            addr: String::new(),
            certificate: None,
            status: NodeStatus::Completed,
            error: None,
            warnings: Vec::new(),
            target_rps: 0.0,
            result: NodeResult {
                tally: Tally {
                    counts: Counts {
                        requests: 900,
                        rejected,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                saturation: SaturationInfo {
                    backpressure_drops,
                    ..Default::default()
                },
                ..Default::default()
            },
        };
        live.end(&[result("two", 5, 60), result("one", 7, 0)]);

        tokio::time::advance(Duration::from_secs(86_400)).await;
        let question = Question {
            agent: Some("one".into()),
            ..Default::default()
        };
        let news = live.look(&id(), &question);
        assert!(!news.more && news.about.is_some());
        let phases: Vec<_> = news.snapshots.iter().map(|s| (s.at, s.phase)).collect();
        let expected = [
            (1.0, Phase::Warmup),
            (2.0, Phase::Running),
            (3.0, Phase::Running),
            (3.0, Phase::Draining),
            (5.0, Phase::Finished),
        ];
        assert_eq!(phases, expected);
        let end = &news.snapshots[4];
        let [one, two] = &end.nodes[..] else {
            panic!("{end:?}");
        };
        assert_eq!([one.state, two.state], [State::Finished, State::Lost]);
        assert_eq!(two.error.as_deref(), Some("no answer for 5s"));
        assert_eq!((one.threads.len(), one.busy.len()), (1, 1));
        assert_eq!((one.threads[0].time, one.busy[0]), (None, None));
        let total = |figures: &Figures, kind| {
            assert_eq!((figures.done, figures.response.p99), (None, None));
            let failed = figures.failed(kind).unwrap();
            (failed.per_sec, failed.total)
        };
        assert_eq!(total(&one.figures, Kind::Rejected), (0.0, 7));
        assert_eq!(total(&two.figures, Kind::Dropped), (0.0, 60));
        assert_eq!(total(&end.figures, Kind::Rejected), (0.0, 12));
        assert_eq!(new(&live, end.number), []);
    }

    /// Otherwise a worker that was late when somebody left would be so for whoever comes
    /// next, and all the time between.
    #[tokio::test(start_paused = true)]
    async fn threads_that_nobody_asks_about_are_not_known() {
        let live = live();
        let mut agents = Agents::new(State::Running);
        live.load_begins(Instant::now());
        let mut heartbeat = |tells: bool| {
            if tells {
                let cause = Some(Cause::NoTimeLeft);
                let threads = vec![Thread { cause, ..worker(0) }];
                let lines = Vec::new();
                live.take(&NodeId("one".into()), Details { threads, lines });
            }
            agents.report(0, 100, 10);
            agents.heartbeat(&live);
        };
        for tells in [true, false, true, false, false, false, true] {
            heartbeat(tells);
        }
        let question = Question {
            agent: Some("one".into()),
            ..Default::default()
        };
        let snapshots = live.look(&id(), &question).snapshots;
        let is_known = snapshots.iter().map(|now| {
            let one = &now.nodes[0];
            let threads = one.threads.iter();
            let known = threads
                .clone()
                .filter(|thread| thread.cause.is_some())
                .count();
            let busy = one.busy.iter().flatten().count();
            assert_eq!((busy, one.busy.len()), (known, 1), "{one:?}");
            // Which threads there are is known all the time.
            assert!(threads.len() == 1 || now.number < 4);
            known == 1
        });
        let expected = [true, true, true, true, false, false, true];
        assert_eq!(is_known.collect::<Vec<_>>(), expected);
    }

    /// Nobody waits for the beginning of such a test.
    #[tokio::test(start_paused = true)]
    async fn a_test_that_never_began_is_over_too() {
        let live = live();
        live.end(&[]);
        let end = |live: &Live| {
            let mut all = new(live, 0);
            assert_eq!(all.len(), 1, "{all:?}");
            all.pop().unwrap()
        };
        let nobody = end(&live);
        assert_eq!((nobody.phase, nobody.nodes.len()), (Phase::Finished, 0));

        // One agent did not like the test.
        begin(&live, "t-1");
        let mut agents = Agents::new(State::Preparing);
        agents.0[0].1 = State::Failed;
        agents.0[0].2 = Some("no such plugin".into());
        agents.tell(&live);
        live.load_ends();
        live.end(&[]);
        let end = end(&live);
        assert_eq!((end.phase, end.at), (Phase::Finished, 0.0));
        let states: Vec<_> = end.nodes.iter().map(|node| node.state).collect();
        assert_eq!(states, [State::Failed, State::Finished]);
        assert_eq!(end.nodes[0].error.as_deref(), Some("no such plugin"));
    }

    /// Whoever shows it says so. Before the test, nobody knows when it will begin.
    #[tokio::test(start_paused = true)]
    async fn an_answer_says_how_old_it_is() {
        let live = live();
        let mut agents = Agents::new(State::Preparing);
        agents.tell(&live);
        tokio::time::advance(Duration::from_secs(4)).await;
        let age = |after| {
            let question = Question {
                after,
                ..Default::default()
            };
            live.look(&id(), &question).age_ms
        };
        assert_eq!(age(0), 4_000);
        agents.enter(State::Running);
        live.load_begins(Instant::now());
        for _ in 0..2 {
            tokio::time::advance(Duration::from_secs(1)).await;
            agents.report(0, 100, 10);
            agents.heartbeat(&live);
        }
        tokio::time::advance(Duration::from_millis(700)).await;
        assert_eq!(age(0), 700);
        assert_eq!(age(3), 700, "also if there is nothing new");
    }

    /// Whoever asks for a lot has to wait until others have got theirs. Whoever watches a
    /// test must not do that every second.
    #[tokio::test(start_paused = true)]
    async fn an_answer_is_as_large_as_was_thought() {
        let live = live();
        let mut agents = Agents::new(State::Running);
        live.load_begins(Instant::now());
        let mut question = Question {
            agent: Some("one".into()),
            lines_after: Some(0),
            ..Default::default()
        };
        let mut sizes = Vec::new();
        let thread = serde_json::json!({
            "role": { "worker": 1 },
            "cpus": "1",
            "time": { "works": 0.123456, "waits": 0.0 },
            "others": { "programs": 0.123456, "interrupts": 0.0, "stolen": 0.0 },
            "figures": {
                "asked": 1000.12, "sent": 1000.12, "done": 1000.12, "late": 0.0,
                "response": { "p50": 1.23456, "p90": 1.23456, "p99": 1.23456 },
                "service": { "p50": 1.23456, "p90": 1.23456, "p99": 1.23456 },
                "in_flight": 10,
            },
        });
        let thread: Thread = serde_json::from_value(thread).unwrap();
        // With all that an agent can put into it.
        let mut longest = thread.clone();
        let name = "\u{1f600}".repeat(1_000);
        longest.cpus = Some(name.clone());
        longest.others.as_mut().unwrap().users = vec![User { name, part: 1.0 }; 100];
        longest.make_harmless();
        for (thread, threads, lines) in [
            (&thread, 1_000, 100),
            (&thread, 10, 3),
            (&thread, 10, 0),
            (&longest, 100, 0),
        ] {
            agents.report(0, 100, 10);
            let line = |number| Line {
                number,
                age_ms: 0,
                level: Level::Info,
                node: None,
                thread: None,
                text: "x".repeat(900),
            };
            let details = Details {
                threads: vec![thread.clone(); threads],
                lines: (1..=lines).map(line).collect(),
            };
            live.take(&NodeId("one".into()), details);
            agents.heartbeat(&live);
            let expected = live.bytes_of_news(&id(), &question);
            let news = live.look(&id(), &question);
            question.advance(&news);
            let size = serde_json::to_string(&news).unwrap().len();
            assert!(
                expected < 3 * size && size < 2 * expected,
                "{size}: {expected}"
            );
            sizes.push(expected);
        }
        assert!(sizes[0] > 256 << 10 && sizes[2] < 10 << 10, "{sizes:?}");
        assert!(sizes[3] < 200 << 10, "{sizes:?}");
        let lines = Question {
            lines_after: Some(0),
            ..Default::default()
        };
        let of_lines = live.bytes_of_news(&id(), &lines);
        assert!(of_lines > 90 << 10, "{of_lines}");
        // Nobody gets the threads of an agent that he does not look at.
        let of_nobody = live.bytes_of_news(&id(), &Question::default());
        assert!(of_nobody < 10 << 10, "{of_nobody}");
        assert_eq!(live.bytes_of_news(&TestId("t-2".into()), &question), 0);
    }

    /// Each part has the age of its own last snapshot, not of the latest one.
    #[tokio::test(start_paused = true)]
    async fn an_earlier_part_is_older() {
        let live = live();
        let mut agents = Agents::new(State::Running);
        live.load_begins(Instant::now());
        for second in 1..=3 {
            tokio::time::advance(Duration::from_secs(1)).await;
            agents.report(0, 100, 10);
            live.take(
                &NodeId("one".into()),
                Details {
                    // One of them fills an answer.
                    threads: (0..1_000).map(worker).collect(),
                    lines: Vec::new(),
                },
            );
            agents.heartbeat(&live);
            assert_eq!(live.look(&id(), &Question::default()).snapshots[0].at, 1.0);
            assert!(second < 2 || live.look(&id(), &Question::default()).more);
        }
        tokio::time::advance(Duration::from_millis(500)).await;
        let mut question = Question {
            agent: Some("one".into()),
            ..Default::default()
        };
        let mut parts = Vec::new();
        loop {
            let news = live.look(&id(), &question);
            question.advance(&news);
            let ends: Vec<_> = news.snapshots.iter().map(|s| s.at).collect();
            parts.push((ends, news.age_ms));
            if !news.more {
                break;
            }
        }
        let expected = [(vec![1.0], 2_500), (vec![2.0], 1_500), (vec![3.0], 500)];
        assert_eq!(parts, expected);
    }

    /// The ID of a test that nobody has submitted says nothing to anybody.
    #[test]
    fn a_test_without_a_name_is_called_like_its_target() {
        let live = Live::new(new_log());
        let config = TestConfig {
            targets: vec!["http://shop.test/".into()],
            ..Default::default()
        };
        let name = |has_name| {
            live.begin(&id(), has_name, &config);
            live.look(&id(), &Question::default()).about.unwrap().1.name
        };
        assert_eq!(name(true), "t-1");
        assert_eq!(name(false), About::new(&config, None, true).name);
    }

    #[tokio::test(start_paused = true)]
    async fn figures_are_those_since_the_last_report() {
        let live = live();
        let mut agents = Agents::new(State::Running);
        live.load_begins(Instant::now());
        agents.heartbeat(&live);
        let nothing = &new(&live, 0)[0];
        assert_eq!(nothing.figures, Figures::default());

        agents.report(0, 1_000, 900);
        agents.report(1, 1_000, 900);
        agents.heartbeat(&live);
        // One misses a report, so its next one is about twice the time.
        agents.report(0, 100, 10);
        agents.report(1, 200, 20);
        agents.report(1, 400, 20);
        tokio::time::advance(Duration::from_millis(3_500)).await;
        agents.heartbeat(&live);
        let now = new(&live, 0).pop().unwrap();
        let [one, two] = &now.nodes[..] else {
            panic!("{now:?}");
        };
        let rates = |f: &Figures| [f.asked, f.sent, f.done].map(|rate| rate.unwrap());
        assert_eq!(rates(&one.figures), [120.0, 100.0, 100.0]);
        assert_eq!(rates(&two.figures), [320.0, 300.0, 300.0]);
        assert_eq!(rates(&now.figures), [440.0, 400.0, 400.0]);
        assert_eq!((now.interval, now.lag), (2.0, 0.5));
        // Of all requests in this time, and not of those before.
        let p50 = |f: &Figures| f.response.p50.unwrap().round();
        assert_eq!([p50(&one.figures), p50(&two.figures)], [10.0, 20.0]);
        assert_eq!(p50(&now.figures), 20.0);
        assert_eq!(one.figures.late, Some(0.1));
        assert_eq!(one.figures.delays.unwrap().worker, 3.0);
        // The longest was in the window that was missed, or in the last.
        assert_eq!(two.figures.delays.unwrap().longest, 3.0);
        let failed = |f: &Figures, kind| {
            let failed = f.failed(kind).unwrap();
            (failed.per_sec, failed.total)
        };
        assert_eq!(failed(&one.figures, Kind::Dropped), (20.0, 40));
        assert_eq!(failed(&two.figures, Kind::Dropped), (20.0, 60));
        assert_eq!(failed(&now.figures, Kind::Rejected), (4.0, 10));
        assert_eq!(now.figures.in_flight, Some(10));

        // Without anything new, these are the latest figures, but not for long.
        tokio::time::advance(Duration::from_secs(1)).await;
        agents.heartbeat(&live);
        let same = new(&live, 0).pop().unwrap();
        assert_eq!((same.figures, same.lag), (now.figures, 1.5));
        tokio::time::advance(Duration::from_secs(2)).await;
        agents.heartbeat(&live);
        let old = new(&live, 0).pop().unwrap();
        assert_eq!((old.figures.done, old.lag), (None, 3.5));

        // What is lost sends nothing, but what it did is part of the whole.
        agents.0[1].1 = State::Lost;
        agents.0[1].2 = Some("no answer for 5s".into());
        agents.report(0, 100, 10);
        agents.heartbeat(&live);
        let last = new(&live, 0).pop().unwrap();
        assert_eq!(rates(&last.figures), [120.0, 100.0, 100.0]);
        assert_eq!(failed(&last.figures, Kind::Dropped), (20.0, 120));
        assert_eq!(last.nodes[1].error.as_deref(), Some("no answer for 5s"));
        assert_eq!(last.nodes[1].figures.done, None);
        assert_eq!(p50(&last.figures), 10.0);
    }

    /// Such an agent does not say what was due, nor when requests waited.
    #[tokio::test(start_paused = true)]
    async fn an_agent_of_an_earlier_release_has_figures_too() {
        let live = live();
        let mut agents = Agents::new(State::Running);
        live.load_begins(Instant::now());
        let old = |report: &mut Option<Arc<WindowReport>>| {
            let report = Arc::make_mut(report.as_mut().unwrap());
            report.load = None;
            report.saturation = SaturationInfo {
                client_signals: vec![ClientSignal::LateStarts],
                backpressure_drops: 7,
                ..Default::default()
            };
        };
        agents.share_out(&live, [150.0, 150.0]);
        for _ in 0..2 {
            tokio::time::advance(Duration::from_secs(1)).await;
            agents.report(0, 100, 10);
            agents.report(1, 100, 10);
            old(&mut agents.0[0].3);
            agents.heartbeat(&live);
        }
        let now = new(&live, 0).pop().unwrap();
        // The leader knows what it told it to do, and the other one what it was.
        let figures = &now.nodes[0].figures;
        assert_eq!((figures.asked, figures.sent), (Some(150.0), Some(100.0)));
        assert_eq!(figures.failed(Kind::Dropped).unwrap().per_sec, 7.0);
        let rates = (now.figures.asked, now.figures.sent);
        assert_eq!(rates, (Some(270.0), Some(200.0)));
        assert_eq!(now.signals.client, [ClientSignal::LateStarts]);
        assert_eq!(now.nodes[1].signals, Signals::default());
    }

    /// An agent that sends nonsense must not bring down its leader.
    #[tokio::test(start_paused = true)]
    async fn odd_reports_do_no_harm() {
        let live = live();
        let mut agents = Agents::new(State::Running);
        live.load_begins(Instant::now());
        agents.report(0, 100, 10);
        agents.report(1, 100, 10);
        agents.heartbeat(&live);
        for change in [
            |report: &mut WindowReport| report.totals.requests = 0,
            |report: &mut WindowReport| report.histograms = Default::default(),
            |report: &mut WindowReport| report.in_flight = u64::MAX,
            |report: &mut WindowReport| report.totals.requests = u64::MAX,
            |report: &mut WindowReport| report.load = Some(Load::default()),
            |report: &mut WindowReport| {
                let load = report.load.as_mut().unwrap();
                (load.secs, load.due) = (f64::NAN, -1e300);
                (load.dropped, load.delayed) = (u64::MAX, 0);
                load.worker_delay_ns = u64::MAX;
                load.longest_delays_ns.clear();
            },
            |report: &mut WindowReport| report.seq = u64::MAX,
        ] {
            agents.report(0, 100, 10);
            agents.report(1, 100, 10);
            agents.heartbeat(&live);
            let odd = Arc::make_mut(agents.0[0].3.as_mut().unwrap());
            odd.seq += 1;
            change(odd);
            agents.heartbeat(&live);
            let now = new(&live, 0).pop().unwrap();
            assert_eq!(now.nodes[1].figures.done, Some(100.0));
            assert_eq!(
                now.number,
                live.look(&id(), &Question::default()).snapshots.len() as u64
            );
            // It is as if this was another agent.
            agents.0[0].3 = None;
            live.with_test(|test, _| test.agents.clear());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn agents_only_tell_more_while_somebody_watches() {
        let live = live();
        let [one, two] = ["one", "two"].map(|name| NodeId(name.into()));
        assert_eq!(live.wants(&one), None);
        let line = |number, text: &str| Line {
            number,
            age_ms: 0,
            level: Level::Warn,
            node: None,
            thread: None,
            text: text.into(),
        };
        live.lock().log.write(Level::Info, None, "before".into());
        begin(&live, "t-1");
        live.lock().log.write(Level::Info, None, "after".into());

        let question = Question {
            agent: Some("one".into()),
            lines_after: Some(0),
            closely: true,
            ..Default::default()
        };
        // It is not there before the leader has asked it.
        live.look(&id(), &question);
        assert_eq!(live.wants(&one), Some(DetailsRequest::default()));
        live.look(&id(), &question);
        // Agents that get ready are asked ten times a second.
        assert_eq!(live.wants(&one), None);
        assert_eq!(live.wants(&two), Some(DetailsRequest::default()));
        let details = |lines, threads| Details { lines, threads };
        live.take(&one, details(vec![line(8, "8"), line(9, "9")], vec![]));
        tokio::time::advance(Duration::from_secs(1)).await;
        let expected = DetailsRequest {
            lines_after: Some(9),
            closely: true,
        };
        assert_eq!(live.wants(&one), Some(expected));
        assert_eq!(live.wants(&two), Some(DetailsRequest::default()));
        live.take(&one, details(vec![line(12, "12")], vec![]));

        // Nothing from before this test, and it says what is missing.
        let lines = live.look(&id(), &question).lines;
        let texts: Vec<_> = lines
            .iter()
            .map(|l| (l.node.as_deref(), &*l.text))
            .collect();
        let one_says = |text| (Some("one"), text);
        assert_eq!(
            texts,
            [
                (None, "after"),
                one_says("8"),
                one_says("9"),
                one_says("(2 lines are missing here)"),
                one_says("12")
            ]
        );
        // Also with a number that no line has yet.
        let ahead = Question {
            lines_after: Some(u64::MAX),
            ..question.clone()
        };
        assert_eq!(live.look(&id(), &ahead).lines, lines);
        let question = Question {
            lines_after: Some(lines[2].number),
            ..question
        };
        assert_eq!(live.look(&id(), &question).lines, lines[3..]);
        // Whoever has a log of its own does not ask for it.
        let news = live.look(&id(), &Question::default());
        assert!(news.lines.is_empty() && !news.more);

        tokio::time::advance(INTEREST).await;
        assert_eq!(live.wants(&one), None);
    }

    #[tokio::test(start_paused = true)]
    async fn only_the_agent_that_is_shown_has_all_its_threads() {
        let live = live();
        let mut agents = Agents::new(State::Running);
        live.load_begins(Instant::now());
        let in_trouble = Thread {
            cause: Some(Cause::NoTimeLeft),
            ..worker(1)
        };
        for n in 0..10 {
            for name in ["one", "two"] {
                // No news is no reason to forget them.
                let threads = match n % 2 {
                    0 => vec![worker(0), in_trouble.clone()],
                    _ => vec![],
                };
                let lines = vec![];
                live.take(&NodeId(name.into()), Details { threads, lines });
            }
            agents.heartbeat(&live);
        }
        let question = Question {
            agent: Some("one".into()),
            ..Default::default()
        };
        let snapshots = live.look(&id(), &question).snapshots;
        let threads = |snapshot: &Snapshot| {
            let threads = snapshot.nodes.iter().map(|node| node.threads.len());
            threads.collect::<Vec<_>>()
        };
        let all: Vec<_> = snapshots.iter().map(threads).collect();
        assert_eq!(all[..6], vec![vec![1, 1]; 6]);
        assert_eq!(all[6..], vec![vec![2, 1]; 4]);
        // How busy they were is known of all.
        assert_eq!(snapshots[0].nodes[1].busy, [Some(40), Some(40)]);

        // Who does nothing is not in trouble.
        agents.enter(State::Draining);
        live.load_ends();
        agents.tell(&live);
        let last = live.look(&id(), &question).snapshots.pop().unwrap();
        assert_eq!(threads(&last), [2, 0]);
        assert_eq!(last.nodes[0].threads[1].cause, None);
        assert_eq!(last.nodes[0].busy, [None, None]);
    }

    /// Otherwise it would fill the memory, and whoever begins to watch would wait for it.
    #[tokio::test(start_paused = true)]
    async fn threads_are_not_kept_if_too_many_are_in_trouble() {
        let live = live();
        let agents = Agents::new(State::Running);
        live.load_begins(Instant::now());
        let in_trouble = |n| Thread {
            cause: Some(Cause::NoTimeLeft),
            ..worker(n)
        };
        for _ in 0..10 {
            for name in ["one", "two"] {
                let threads = (0..40).map(in_trouble).collect();
                let lines = vec![];
                live.take(&NodeId(name.into()), Details { threads, lines });
            }
            agents.heartbeat(&live);
        }
        let snapshots = live.look(&id(), &Question::default()).snapshots;
        let threads = snapshots.iter().map(|now| now.nodes[1].threads.len());
        assert_eq!(
            threads.collect::<Vec<_>>(),
            [[0; 6].as_slice(), &[40; 4]].concat()
        );
        assert!(!snapshots[0].nodes[1].knows_threads());
    }

    #[test]
    fn what_a_test_sends_is_hidden_from_others() {
        let levels = [
            Level::Error,
            Level::Warn,
            Level::Info,
            Level::Debug,
            Level::Trace,
        ];
        let line = |level| Line {
            number: 1,
            age_ms: 0,
            level,
            node: None,
            thread: None,
            text: "open".into(),
        };
        let node = Node {
            error: Some("open".into()),
            ..Default::default()
        };
        let snapshot = Snapshot {
            nodes: vec![node, Node::default()],
            ..Default::default()
        };
        let news = News {
            lines: levels.map(line).into(),
            snapshots: vec![snapshot],
            ..Default::default()
        };
        let left = |has_plugin| {
            let mut news = news.clone();
            news.hide_content(has_plugin);
            let lines = news.lines.iter().map(|line| line.text == "open");
            let errors = news.snapshots[0]
                .nodes
                .iter()
                .map(|node| node.error.clone());
            (lines.collect::<Vec<_>>(), errors.collect::<Vec<_>>())
        };
        let (all, open) = ([true, true, true, false, false], Some("open".to_string()));
        assert_eq!(left(false), (all.into(), vec![open, None]));
        assert_eq!(
            left(true),
            (vec![false; 5], vec![Some(HIDDEN.into()), None])
        );
    }

    /// They can quote what was sent.
    #[test]
    fn messages_of_failed_requests_are_hidden_from_others() {
        let line = |text: String| Line {
            number: 1,
            age_ms: 0,
            level: Level::Warn,
            node: None,
            thread: None,
            text,
        };
        // As an agent writes it, and as a leader repeats it.
        let texts = ["", "agent-1: "].map(|by| {
            line(format!(
                "{by}{REQUEST_FAILED}secret kind=\"rejected\"\nsecret"
            ))
        });
        let mut news = News {
            lines: texts.into(),
            ..Default::default()
        };
        news.hide_content(false);
        let left: Vec<_> = news.lines.iter().map(|line| line.text.as_str()).collect();
        let expected = ["", "agent-1: "].map(|by| format!("{by}a request failed: {HIDDEN}"));
        assert_eq!(left, expected);
    }

    #[tokio::test(start_paused = true)]
    async fn a_large_test_comes_in_several_answers() {
        let live = live();
        live.load_begins(Instant::now());
        let mut agents = Agents::new(State::Running);
        let more = (2..50).map(|n| (NodeId(format!("agent-{n}")), State::Running, None, None));
        agents.0.extend(more);
        // Whoever submits a test decides how long these are.
        let long = |n: usize| format!("{n} {}", "x".repeat(2_000));
        let limits =
            (0..1_000).map(|n| serde_json::json!({"id": long(n), "state": {"limit": 1.0}}));
        let steps = (0..50_000).map(|n| serde_json::json!({"offset_secs": n, "rps": n}));
        let params = serde_json::json!({
            "constraints": limits.collect::<Vec<_>>(), "binding": long(500),
            "steps": steps.collect::<Vec<_>>(), "current_step_index": 7,
        });
        let info = netanvil_types::ControllerInfo {
            controller_type: netanvil_types::ControllerType::Step,
            current_rps: 1.0,
            editable_actions: Vec::new(),
            params,
        };
        live.set_control(&ControllerView {
            info,
            held: false,
            held_rps: None,
            before_pause: None,
        });
        (agents.0[7].1, agents.0[7].2) = (State::Failed, Some("ä".repeat(100_000)));
        let count = 200;
        for _ in 0..count {
            for agent in 0..agents.0.len() {
                // Without histograms, which would only take time.
                let mut report = agents.0[agent].3.as_deref().cloned().unwrap_or_default();
                report.seq += 1;
                report.elapsed_secs += 1.0;
                report.totals.requests += 1_000;
                agents.0[agent].3 = Some(Arc::new(report));
            }
            tokio::time::advance(Duration::from_secs(1)).await;
            agents.heartbeat(&live);
        }
        for n in 0..90 {
            let text = format!("{n} {}", "x".repeat(5_000));
            live.lock().log.write(Level::Info, None, text);
        }
        let mut question = Question {
            lines_after: Some(0),
            ..Default::default()
        };
        let (mut snapshots, mut lines, mut answers) = (0, 0, 0);
        loop {
            let news = live.look(&id(), &question);
            let size = serde_json::to_vec(&news).unwrap().len();
            assert!(size < 600_000, "{size} bytes");
            let error = news.snapshots[0].nodes[7].error.as_ref();
            assert_eq!(error.unwrap().chars().count(), LONGEST_ERROR + 1);
            answers += 1;
            question.after = news.snapshots.last().map_or(question.after, |s| s.number);
            let last = news.lines.last().map(|line| line.number);
            question.lines_after = last.or(question.lines_after);
            snapshots += news.snapshots.len();
            lines += news.lines.len();
            if !news.more {
                break;
            }
        }
        assert_eq!((snapshots, lines), (count, 90));
        assert!(answers > 3, "{answers} answers");
    }
}
