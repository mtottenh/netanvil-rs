//! From figures to an answer: what is wrong, where, and why.
//!
//! The same trouble in many places is one problem of what they have in common. If
//! most threads of an agent are late, that is about the agent. If most agents are,
//! it is about the test.
//!
//! The limits are those of the engine, which says in `signals` what it counts as
//! saturation, but they apply to each interval, agent and thread. So there can be
//! trouble here that is too short or too small for the result. Three rules are only here:
//! a rate is low below 99% and not only below 90%, a target that answers less than it gets is
//! slow, also if nothing has failed yet, and requests that wait for a connection count while
//! they wait, but for the engine only once they are done.

use netanvil_proto::history::History;
use netanvil_proto::watch::{
    About, By, Cause, Figures, Kind, Needs, Node, Quantiles, Role, Secs, Snapshot, State, Thread,
    Time,
};
use netanvil_types::{ClientSignal, ServerSignal};

use crate::fmt;
use crate::model::{figures_of, workers, Moment, Place};

/// How something is, worst first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Word {
    Lost,
    /// It may be lost.
    Silent,
    Stuck,
    Fails,
    Slow,
    Late,
    /// Requests wait for a connection. The target may be too slow for them, or not.
    Waits,
    Low,
    /// Not a trouble, but it may explain one.
    Note,
    Unknown,
    Ok,
}

impl Word {
    pub fn text(self) -> &'static str {
        match self {
            Self::Lost => "LOST",
            Self::Silent => "LOST?",
            Self::Stuck => "STUCK",
            Self::Fails => "FAILS",
            Self::Slow => "SLOW",
            Self::Late => "LATE",
            Self::Waits => "WAITS",
            Self::Low => "LOW",
            Self::Note => "note",
            Self::Unknown => "?",
            Self::Ok => "ok",
        }
    }

    pub fn is_trouble(self) -> bool {
        self < Self::Note
    }
}

/// What is not as it should be. Requests that wait for a connection are about the load: nobody
/// can tell whether there are too few connections or the target is too slow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Side {
    Load,
    Target,
    Client,
}

/// What tells one problem from another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Topic {
    pub place: Place,
    pub side: Side,
    pub word: Word,
    /// Empty unless it is a note, as there can be several.
    pub note: String,
}

#[derive(Debug, Clone)]
pub struct Problem {
    pub topic: Topic,
    /// Short, for a list.
    pub text: String,
    /// What it means and what helps.
    pub advice: String,
    pub since: Secs,
    /// It is part of a problem of the whole test, so it is only shown where it is.
    pub is_part: bool,
    /// The log says that it is there.
    pub(crate) is_told: bool,
}

impl Problem {
    fn new(
        place: &Place,
        side: Side,
        word: Word,
        text: impl Into<String>,
        advice: impl Into<String>,
    ) -> Self {
        let topic = Topic {
            place: place.clone(),
            side,
            word,
            note: String::new(),
        };
        Self {
            topic,
            text: text.into(),
            advice: advice.into(),
            since: 0.0,
            is_part: false,
            is_told: false,
        }
    }

    pub fn place(&self) -> &Place {
        &self.topic.place
    }

    pub fn word(&self) -> Word {
        self.topic.word
    }
}

const LATE: f64 = 0.10;
const FAILING: f64 = 0.05;
const TOO_LOW: f64 = 0.99;
/// How many intervals it takes at most to tell something from chance.
const TO_BE_CERTAIN: usize = 30;
/// How many requests each connection must have had to say how long one needs it. If answers
/// come all at once, chance can add or take one.
const USES: f64 = 5.0;
/// Less than this part of the time is not called waiting for a CPU.
const WAITS: f64 = 0.05;
/// A target that answers fewer requests than are sent falls behind. A single
/// interval with fewer answers says little.
const ANSWERED: f64 = 0.90;
const BEHIND_FOR: usize = 3;
/// After so many intervals, it is known what the target does at a rate.
const HELD_FOR: usize = 2 * BEHIND_FOR;
/// With few requests, so many intervals are needed to tell a small part of them from chance.
const LOOKS_BACK: usize = 60;
/// If more requests can be in flight than there are connections, some wait for one at the end
/// of at least one of so many intervals.
const LATELY: usize = 5;
/// The engine calls answers slow by themselves if they take longer, in milliseconds.
const SLOW_ANSWERS: f64 = 5_000.0;

// --- Threads ------------------------------------------------------------------------

pub fn word_of_thread(thread: &Thread) -> Word {
    let has_reported = match thread.role {
        Role::Timer => thread.figures.sent.is_some(),
        Role::Worker(_) => thread.figures.in_flight.is_some(),
    };
    match thread.cause {
        Some(Cause::Silent) => Word::Stuck,
        Some(_) => Word::Late,
        None if has_reported => Word::Ok,
        None => Word::Unknown,
    }
}

/// `CPU 5`, or `CPUs 0-3`.
pub fn cpus_of(thread: &Thread) -> String {
    match thread.cpus.as_deref() {
        None => "a CPU".into(),
        Some(cpus) if cpus.contains(|c: char| !c.is_ascii_digit()) => format!("CPUs {cpus}"),
        Some(cpu) => format!("CPU {cpu}"),
    }
}

/// What to do about somebody who takes the CPU of a thread.
fn against(by: By, thread: &Thread) -> String {
    let cpus = cpus_of(thread);
    let users = thread.others.as_ref().map_or(&[][..], |o| &o.users);
    match (by, users) {
        (By::Programs, []) => format!(
            "Other threads or programs use it. Keep them off {cpus}, or give the test other CPUs \
             with --cpu-layout."
        ),
        (By::Programs, [first, ..]) if first.name.ends_with(" of this test") => format!(
            "The {} takes {} of it. Each thread of a test needs a CPU of its own: use fewer \
             workers (--cores), or say with --cpu-layout who runs where.",
            first.name,
            fmt::part(first.part)
        ),
        (By::Programs, [first, ..]) => format!(
            "{} takes {} of it. Keep others off {cpus}, or give the test other CPUs with \
             --cpu-layout.",
            capital(&first.name),
            fmt::part(first.part)
        ),
        (By::Interrupts, _) => format!(
            "The kernel handles interrupts and packets of the network there. Those of a network \
             card can go to other CPUs than {cpus} (/proc/irq/N/smp_affinity_list), those of a \
             target on this machine cannot."
        ),
        (By::Hypervisor, _) => "The hypervisor gives it to other machines meanwhile. Use a \
                                machine with CPUs of its own."
            .into(),
        (By::Quota, _) => "This process may use only so much CPU time, as in a container with a \
                           limit, and has used it up. Raise that limit, or lower the rate."
            .into(),
        (By::Unknown, _) => "Something uses it that cannot be seen from here.".into(),
    }
}

fn no_time_left(time: Time) -> String {
    let works = fmt::part(time.works);
    // Others take the rest, which is worth a word, but not the reason.
    match time.waits > WAITS {
        true => format!(
            "has no time left, works {works}, waits {}",
            fmt::part(time.waits)
        ),
        false => format!("has no time left, works {works}"),
    }
}

/// What is wrong with a thread, and what helps.
fn describe(cause: Cause, thread: &Thread) -> (String, String) {
    let time = thread.time.unwrap_or_default();
    let cpus = cpus_of(thread);
    let is_timer = thread.role == Role::Timer;
    let others = thread.others.as_ref();
    match cause {
        Cause::CpuTaken(By::Quota) => (
            "had to stop: its CPU time is used up".into(),
            against(By::Quota, thread),
        ),
        // The thread itself does not notice these.
        Cause::CpuTaken(by @ (By::Interrupts | By::Hypervisor)) if time.waits < WAITS => {
            let (who, part) = match by {
                By::Interrupts => ("interrupts", others.map_or(0.0, |o| o.interrupts)),
                _ => ("the hypervisor", others.map_or(0.0, |o| o.stolen)),
            };
            let text = format!("{who} took {} of {cpus}", fmt::part(part));
            (text, against(by, thread))
        }
        Cause::CpuTaken(by) => {
            let waits = fmt::part(time.waits);
            let who = others.and_then(|others| others.users.first());
            let who = who.filter(|_| by == By::Programs);
            let who = who.map_or(String::new(), |user| format!(": {}", user.name));
            (
                format!("waits {waits} of the time for {cpus}{who}"),
                format!(
                    "It was ready to run, but had to wait for {cpus}. {}",
                    against(by, thread)
                ),
            )
        }
        Cause::NoTimeLeft if is_timer => (
            no_time_left(time),
            "One thread hands out all requests, and cannot do more on this CPU. Use more agents, \
             or a lower rate."
                .into(),
        ),
        Cause::NoTimeLeft => (
            no_time_left(time),
            "Its CPU is not fast enough for its part of the load. Use more workers (--cores) or \
             more agents, or make the requests cheaper to generate."
                .into(),
        ),
        Cause::SlowTasks => {
            let wait = fmt::ms(thread.figures.delays.map(|delays| delays.tasks));
            (
                format!("requests wait {wait} ms for each other"),
                format!(
                    "Its requests wait {wait} ms on average for others in the same worker, while \
                     its CPU has time left. Most likely a plugin takes long for each request."
                ),
            )
        }
        Cause::Silent => (
            format!(
                "has not reported for {}",
                seconds(thread.silent.unwrap_or_default())
            ),
            "It should report twice in each interval. Most likely a call of a plugin has not \
             returned. Until it does, this worker sends nothing."
                .into(),
        ),
        Cause::Unclear => (
            match is_timer {
                true => "hands out requests late".into(),
                false => "starts requests late".into(),
            },
            match thread.time.is_some() && thread.others.is_some() {
                true => {
                    "Neither its own work nor other programs explain it, so the reason is not \
                     known."
                }
                // Such as in the first interval, which began before anybody looked.
                false => {
                    "What it and its CPU did meanwhile was not measured, so the reason is not \
                     known."
                }
            }
            .into(),
        ),
    }
}

pub fn seconds(secs: Secs) -> String {
    match secs {
        secs if secs < 120.0 => format!("{secs:.0} s"),
        secs => fmt::clock(secs),
    }
}

pub fn capital(text: &str) -> String {
    let mut chars = text.chars();
    let first = chars.next().into_iter().flat_map(char::to_uppercase);
    first.chain(chars).collect()
}

/// What is wrong with a thread, without the time since when.
pub fn of_thread(node: &str, thread: &Thread) -> Option<Problem> {
    let (text, advice) = describe(thread.cause?, thread);
    let place = Place::Thread(node.to_string(), thread.role);
    let word = word_of_thread(thread);
    Some(Problem::new(&place, Side::Client, word, text, advice))
}

// --- Nodes --------------------------------------------------------------------------

/// What an agent is in trouble with that has most of its workers in the same.
fn common(node: &Node, here: &Place, on_agents: bool) -> Option<Problem> {
    // Of an agent that nobody looks at, there are only the threads in trouble.
    let all = workers(node).count().max(node.busy.len());
    let causes: Vec<_> = workers(node).filter_map(|t| Some((t, t.cause?))).collect();
    let kind = std::mem::discriminant::<Cause>;
    let same = |one: &Cause| causes.iter().filter(|(_, c)| kind(c) == kind(one)).count();
    let mut all_causes = causes.iter();
    let (first, cause) = all_causes.find(|(_, cause)| all > 1 && same(cause) * 2 > all)?;
    let of = format!("{} of {all} workers", same(cause));
    let (text, advice) = describe(*cause, first);
    let (text, advice) = match cause {
        Cause::NoTimeLeft => (
            format!("{of} have no time left"),
            match on_agents {
                true => {
                    "The load is too high for this machine. Give it more cores or a smaller \
                         share, or add agents."
                }
                false => {
                    "The load is too high for these workers. Use more of them (--cores), a \
                          lower rate, or several machines (netanvil-cli leader)."
                }
            }
            .into(),
        ),
        Cause::SlowTasks => (
            format!("in {of}, requests wait for each other"),
            "Requests wait for others in the same worker, while the CPUs have time left. Most \
             likely a plugin takes long for each request."
                .into(),
        ),
        Cause::Silent => (format!("{of} do not report"), advice),
        Cause::CpuTaken(By::Quota) => {
            (format!("{of} had to stop: the CPU time is used up"), advice)
        }
        Cause::CpuTaken(_) => (
            format!("{of} wait for their CPUs"),
            format!("One of them, {}, {text}. {advice}", first.role),
        ),
        Cause::Unclear => (format!("{of} start requests late"), advice),
    };
    let word = word_of_thread(first);
    Some(Problem::new(here, Side::Client, word, text, advice))
}

/// The most frequent failure that the target has a part in.
fn main_failure(figures: &Figures) -> Kind {
    let of_target = Kind::ALL.iter().copied().filter(|kind| kind.is_of_target());
    let rate = |kind: &Kind| figures.failed(*kind).map_or(0.0, |failed| failed.per_sec);
    let most = of_target.max_by(|a, b| rate(a).total_cmp(&rate(b)));
    most.unwrap_or(Kind::Rejected)
}

pub fn name_of(kind: Kind) -> &'static str {
    match kind {
        Kind::Rejected => "rejected",
        Kind::TimedOut => "timed out",
        Kind::NoConnection => "no connection",
        Kind::Broken => "broken",
        Kind::FailedHere => "failed here",
        Kind::Dropped => "dropped, busy",
        Kind::NotSent => "not sent, limit",
        Kind::NotGenerated => "not generated",
    }
}

pub fn meaning_of(kind: Kind) -> &'static str {
    match kind {
        Kind::Rejected => "The target answered with an error.",
        Kind::TimedOut => "The target did not answer in time.",
        Kind::NoConnection => "There was no connection to the target.",
        Kind::Broken => "The exchange with the target failed half way.",
        Kind::FailedHere => "It failed in this client; the target is not involved.",
        Kind::Dropped => "Not sent: the client was too far behind to take it.",
        Kind::NotSent => "Not sent: too many others are still unanswered.",
        Kind::NotGenerated => "The generator or plugin made no request.",
    }
}

/// How many requests were due, at least and at most, and how many were sent. Workers report
/// twice in an interval, so when the rate changes, up to half of that can still be missing.
fn due_and_sent(
    figures: &Figures,
    before: Option<&Figures>,
    interval: Secs,
) -> Option<([f64; 2], f64)> {
    let asked = figures.asked?;
    let before = before.and_then(|before| before.asked).unwrap_or(asked);
    let half_changed = (asked + before) / 2.0;
    let due = [asked.min(half_changed), asked.max(half_changed)];
    Some((due.map(|due| due * interval), figures.sent? * interval))
}

/// How many of so many requests more or less can be chance.
fn by_chance(about: &About, requests: f64) -> f64 {
    // With 100 agents, something that is as rare as one of 5,000 happens every minute or so.
    let spread = if about.is_random { 5.0 } else { 3.5 };
    spread * requests.sqrt() + 1.0
}

/// Whether something is so beyond what chance explains. A few requests say little, so the
/// intervals before count, too, as long as it was so in each of them. `latest` begins with
/// the one in question and goes back in time. `is_so` gets how many requests were due and
/// sent, and how many of these can be chance.
fn is_certain<'a>(
    about: &About,
    latest: impl Iterator<Item = &'a Snapshot>,
    place: &Place,
    which_due: fn([f64; 2]) -> f64,
    is_so: fn(f64, f64, f64) -> bool,
) -> bool {
    let mut latest = latest.take(TO_BE_CERTAIN).peekable();
    // Those that wait for a connection are known not to have been sent.
    let is_explained = latest.peek().and_then(|now| figures_of(now, place));
    let is_explained = is_explained.is_some_and(waits_for_connections);
    let (mut all_due, mut all_sent) = (0.0, 0.0);
    while let Some(now) = latest.next() {
        let before = latest.peek().and_then(|before| figures_of(before, place));
        let figures = figures_of(now, place);
        let known = figures.and_then(|figures| due_and_sent(figures, before, now.interval));
        let Some((due, mut sent)) = known else {
            return false;
        };
        if *place == Place::Test {
            // These may have sent all that they should, but not more.
            let silent = now.nodes.iter().filter(|node| node.state == State::Silent);
            let theirs: f64 = silent.filter_map(|node| node.figures.asked).sum();
            sent += theirs * now.interval;
        }
        let due = which_due(due);
        if !is_so(due, sent, 0.0) {
            return false;
        }
        (all_due, all_sent) = (all_due + due, all_sent + sent);
        let chance = match is_explained {
            true => 1.0,
            false => by_chance(about, all_due),
        };
        if is_so(all_due, all_sent, chance) {
            return true;
        }
    }
    false
}

/// Whether less is sent than asked for.
pub fn is_low<'a>(
    about: &About,
    latest: impl Iterator<Item = &'a Snapshot>,
    place: &Place,
) -> bool {
    let is_so = |due, sent, chance| sent + chance < TOO_LOW * due;
    is_certain(about, latest, place, |[least, _]| least, is_so)
}

/// Whether far more is sent than asked for. After a time without the client, or with too few
/// connections, it sends all that was due meanwhile.
pub fn catches_up<'a>(
    about: &About,
    latest: impl Iterator<Item = &'a Snapshot>,
    place: &Place,
) -> bool {
    let is_so = |due, sent, chance| sent - chance > 1.1 * due;
    is_certain(about, latest, place, |[_, most]| most, is_so)
}

/// All of them, the latest first.
fn back_from<'a>(
    now: &'a Snapshot,
    history: &'a History<Moment>,
) -> impl Iterator<Item = &'a Snapshot> {
    let earlier = history.iter().rev().map(|moment| &moment.now);
    std::iter::once(now).chain(earlier)
}

/// Whether more requests wait for a connection than chance explains, and more than a small
/// part of all. With enough connections, there would hardly ever be so many at the same time.
pub fn waits_for_connections(figures: &Figures) -> bool {
    let (Some(waiting), Some(in_flight)) = (figures.waiting, figures.in_flight) else {
        return false;
    };
    let used = in_flight.saturating_sub(waiting) as f64;
    let waiting = waiting as f64;
    waiting > 3.0 * used.sqrt() + 1.0 && waiting > LATE * in_flight as f64
}

/// Whether requests that were answered in the first of these may have waited for a connection,
/// judging by how long they took. `latest` goes back in time.
pub fn have_waited<'a>(latest: impl Iterator<Item = &'a Snapshot>, place: &Place) -> bool {
    let mut latest = latest.peekable();
    let Some(now) = latest.peek() else {
        return false;
    };
    let p99 = figures_of(now, place).and_then(|figures| figures.response.p99);
    let began = now.at - now.interval - p99.unwrap_or_default() / 1e3;
    let mut latest = latest.take_while(|now| now.at >= began);
    latest.any(|now| figures_of(now, place).is_some_and(waits_for_connections))
}

/// Whether any request waited for a connection at the end of one of the latest of these, if
/// only for a moment. If the limit of requests in flight was reached as well, it is higher than
/// the number of connections.
fn some_waited<'a>(latest: impl Iterator<Item = &'a Snapshot>, place: &Place) -> bool {
    let mut latest = latest.take(LATELY);
    latest.any(|now| figures_of(now, place).is_some_and(|figures| figures.waiting > Some(0)))
}

/// What the requests of this test need. With HTTP/2 that is a stream. But the client only
/// counts who waits for a connection, so if any do, it is for that.
pub fn needs_of(about: &About, figures: &Figures) -> Needs {
    let wait = figures.delays.and_then(|delays| delays.connection);
    let any_waits = figures.waiting > Some(0) || wait > Some(0.5);
    match about.needs {
        Needs::Stream | Needs::Unknown if any_waits => Needs::Connection,
        needs => needs,
    }
}

/// What requests can wait for.
pub fn awaited(needs: Needs) -> &'static str {
    match needs {
        Needs::Connection => "connection",
        Needs::UdpSocket | Needs::DnsSocket => "socket",
        Needs::Stream => "stream",
        Needs::Nothing | Needs::Unknown => "connection, socket or stream",
    }
}

/// Whether so many requests ended without an answer that it matters whether they were sent.
fn end_unanswered(needs: Needs, figures: &Figures) -> bool {
    let of = |kind| figures.failed(kind).map_or(0.0, |failed| failed.per_sec);
    let given_up = match needs {
        // Those with a socket are given up, too, if others need it.
        Needs::UdpSocket | Needs::DnsSocket => of(Kind::FailedHere),
        _ => 0.0,
    };
    of(Kind::TimedOut) + given_up > (1.0 - TOO_LOW) * figures.done.unwrap_or_default()
}

/// Why nobody knows how many requests were sent in the latest of these, if that is so. If
/// it is not known how many wait, `is_slow` says whether the target seems to be.
pub fn may_be_unsent<'a>(
    about: &About,
    latest: impl Iterator<Item = &'a Snapshot>,
    place: &Place,
    is_slow: bool,
) -> Option<&'static str> {
    let mut latest = latest.peekable();
    let figures = figures_of(latest.peek()?, place)?;
    let end_unanswered = end_unanswered(about.needs, figures);
    match figures.waiting {
        Some(_) => (end_unanswered && have_waited(latest, place)).then_some("as some end unsent"),
        None => (end_unanswered || is_slow).then_some("as some may wait unsent"),
    }
}

/// What requests do to their connections while none of these is free.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Usage {
    pub connections: f64,
    /// How many requests they take in a second.
    per_sec: f64,
}

impl Usage {
    /// How long a request needs its connection on average, in milliseconds.
    pub fn time(self) -> f64 {
        self.connections / self.per_sec * 1e3
    }
}

/// How the connections were used in the latest of these, from as many as it takes to know
/// that. `latest` goes back in time.
pub fn usage<'a>(latest: impl Iterator<Item = &'a Snapshot>, place: &Place) -> Option<Usage> {
    let (mut all, mut sent, mut time) = (None, 0.0, 0.0);
    for now in latest {
        let figures = figures_of(now, place)?;
        // With one agent more or less, there are others.
        let busy = figures.busy_connections?;
        let connections = *all.get_or_insert(busy) as f64;
        sent += figures.sent.filter(|_| all == Some(busy))? * now.interval;
        time += now.interval;
        if sent >= USES * connections {
            return Some(Usage {
                connections,
                per_sec: sent / time,
            });
        }
    }
    None
}

/// What the time from the start of a request is about, without the wait for a connection. If
/// nobody knows how many wait, it can be a part of that.
pub fn of_target(figures: &Figures) -> &'static str {
    match figures.waiting {
        Some(_) => "at the target",
        None => "from the start",
    }
}

/// Whether the target answers less than it gets.
pub fn is_behind(figures: &Figures) -> bool {
    let (Some(sent), Some(done)) = (figures.sent, figures.done) else {
        return false;
    };
    sent > 0.0 && done < ANSWERED * sent
}

/// What the figures and the engine say about a node or the whole test.
struct Seen<'a> {
    about: &'a About,
    place: &'a Place,
    figures: &'a Figures,
    /// The time that these are about.
    interval: Secs,
    target: &'a [ServerSignal],
    client: &'a [ClientSignal],
    /// The part of the requests that the target answers, if that is too little and has been so
    /// for long enough.
    answers_only: Option<f64>,
    is_low: bool,
    /// Requests waited for a connection lately, maybe only a few.
    some_waited: bool,
    usage: Option<Usage>,
    /// On so many of these agents, the limit on open files allows no more connections.
    too_few_files_on: (usize, usize),
}

impl Seen<'_> {
    fn problem(&self, side: Side, word: Word, text: String, advice: &str) -> Problem {
        Problem::new(self.place, side, word, text, advice)
    }

    fn fails(&self) -> Option<Problem> {
        let failed = self.figures.failed_by_target();
        let failed = failed.filter(|part| *part > FAILING)?;
        let kind = main_failure(self.figures);
        let of = |kind| self.figures.failed(kind).unwrap_or_default().per_sec;
        let of_target = Kind::ALL.iter().copied().filter(|kind| kind.is_of_target());
        let mostly = match of(kind) < 0.99 * of_target.map(of).sum::<f64>() {
            true => ", mostly",
            false => ":",
        };
        let (failed, name) = (fmt::part(failed), name_of(kind));
        let text = format!("{failed} of the requests{mostly} {name}");
        Some(self.problem(Side::Target, Word::Fails, text, meaning_of(kind)))
    }

    fn fails_here(&self) -> Option<Problem> {
        if self.client.contains(&ClientSignal::Errors) {
            let failed = |kind| self.figures.failed(kind);
            let of = |kind| failed(kind).map_or(0.0, |failed| failed.per_sec);
            let kind = match of(Kind::NotGenerated) > of(Kind::FailedHere) {
                true => Kind::NotGenerated,
                false => Kind::FailedHere,
            };
            let text = format!("requests fail in the client: {}", name_of(kind));
            let advice = format!("{} The log may say why.", meaning_of(kind));
            return Some(self.problem(Side::Client, Word::Fails, text, &advice));
        }
        None
    }

    /// Whether more than a few requests ended for lack of a connection. The engine has the
    /// same signal for those that got one after a long wait.
    fn many_gave_up(&self) -> bool {
        let given_up = self.figures.failed(Kind::FailedHere).unwrap_or_default();
        let done = self.figures.done.unwrap_or_default();
        // With these, most of them failed for another reason.
        let is_other = self.client.contains(&ClientSignal::Errors);
        let few = self.client.contains(&ClientSignal::TooFewConnections);
        few && !is_other && given_up.per_sec > FAILING * done
    }

    /// Requests waited for longer than for the target. With other errors in the client, that is
    /// not certain, as those that gave up lead to the same signal.
    fn has_waited_long(&self) -> bool {
        self.client.contains(&ClientSignal::TooFewConnections)
            && !self.client.contains(&ClientSignal::Errors)
            && !self.many_gave_up()
    }

    fn gives_up(&self) -> Option<Problem> {
        self.many_gave_up().then(|| {
            // Datagrams are also given up if they come near the limit of requests in flight.
            let has_enough = match self.needs() {
                Needs::Nothing => true,
                Needs::UdpSocket | Needs::DnsSocket => {
                    self.figures.waiting.is_some() && !self.some_waited
                }
                _ => false,
            };
            if has_enough {
                let text = "requests are given up, as too many wait for an answer";
                let advice = "The target is slow or does not answer, or answers get lost. With a \
                              higher --max-in-flight, requests can wait longer for theirs.";
                return self.problem(Side::Load, Word::Fails, text.into(), advice);
            }
            let text = format!("too few {} for the requests that wait", self.several());
            self.problem(Side::Load, Word::Fails, text, &self.for_connections())
        })
    }

    fn needs(&self) -> Needs {
        needs_of(self.about, self.figures)
    }

    /// Of what requests can wait for.
    fn several(&self) -> &'static str {
        match self.needs() {
            Needs::Connection => "connections",
            Needs::UdpSocket | Needs::DnsSocket => "sockets",
            Needs::Stream => "streams",
            Needs::Nothing | Needs::Unknown => "connections, sockets or streams",
        }
    }

    /// How to get more connections: the option for that, and what else there is to say.
    fn how_to_get_more(&self) -> (&'static str, String) {
        if self.figures.too_few_files {
            let files = " The limit on open files (ulimit -n) allows no more here, whatever \
                         --max-connections says.";
            return ("", files.into());
        }
        let (option, mut more) = match self.needs() {
            Needs::Connection => (" (--max-connections)", String::new()),
            Needs::UdpSocket => (" (--udp-max-sockets)", String::new()),
            Needs::DnsSocket => (
                "",
                " More workers (--cores) or agents have more of them, and so has each with a \
                 higher limit on open files (ulimit -n)."
                    .into(),
            ),
            Needs::Stream => (
                "",
                " The server says how many there are on a connection. Each worker has one, so \
                 more workers (--cores) or agents can have more of them."
                    .into(),
            ),
            Needs::Nothing | Needs::Unknown => ("", String::new()),
        };
        if let (few @ 1.., all) = self.too_few_files_on {
            more += &format!(
                " On {few} of {all} agents, the limit on open files (ulimit -n) allows no more."
            );
        }
        (option, more)
    }

    /// What helps if there are too few connections. Whether the target should need less time
    /// is for others to say.
    fn for_connections(&self) -> String {
        let several = self.several();
        let (option, more) = self.how_to_get_more();
        // If one of several targets hangs, its connections are in use for as long as anybody
        // waits, and that says nothing about the others.
        let known = self.usage.zip(self.figures.asked);
        let known = known.filter(|_| !self.about.several_targets);
        let Some((usage, asked)) = known else {
            let only_one = match self.about.several_targets {
                true => " A single one of the targets can be the reason.",
                false => "",
            };
            return format!(
                "The target is slow or does not answer, or there are too few {several} for the \
                 rate{option}.{more}{only_one}"
            );
        };
        let advice = match asked / usage.per_sec {
            times if times >= 1.05 => format!(
                "The rate needs at least about {} times as many{option}, or a faster target.{more}",
                fmt::rate(times, 7)
            ),
            times if times < 0.95 => format!(
                "That is enough for the rate now. What still waits is from before, and gets \
                 less by {} requests/s.",
                fmt::rate(usage.per_sec - asked, 11)
            ),
            _ => format!("The rate needs a few more{option}, or a faster target.{more}"),
        };
        let in_use = match usage.connections {
            1.0 => format!("The only {} is", awaited(self.needs())),
            all => format!("All {} {several} are", fmt::count(all)),
        };
        let time = fmt::ms(Some(usage.time()));
        format!("{in_use} in use, and a request needs one for {time} ms on average. {advice}")
    }

    /// Some wait now, or those that were answered have waited for longer than the target took.
    fn waits(&self) -> Option<Problem> {
        let f = self.figures;
        // If nothing is answered, that is why. And some may have given up already.
        if self.target.contains(&ServerSignal::NoResponses) || self.many_gave_up() {
            return None;
        }
        let one = awaited(self.needs());
        let mut text = if waits_for_connections(f) {
            let [waiting, all] = [f.waiting?, f.in_flight?].map(|n| fmt::count(n as f64));
            format!("{waiting} of {all} requests wait for a {one}")
        } else if self.has_waited_long() {
            let wait = fmt::ms(f.delays.and_then(|delays| delays.connection));
            format!("requests waited {wait} ms for a {one}, longer than for the target")
        } else {
            return None;
        };
        if self.target.contains(&ServerSignal::InFlightLimit) {
            text += ", more are not sent";
        }
        Some(self.problem(Side::Load, Word::Waits, text, &self.for_connections()))
    }

    fn slow(&self) -> Option<Problem> {
        let f = self.figures;
        let waiting = f.in_flight.map(|n| fmt::count(n as f64));
        let waiting = waiting.unwrap_or(fmt::UNKNOWN.into());
        // Without answers, a request is done when it is written, and a target that does not
        // read holds that up.
        let (answers, answer, answered) = match self.about.no_answers {
            true => ("reads", "read", "read"),
            false => ("answers", "answer", "answered"),
        };
        let (one, several) = (awaited(self.needs()), self.several());
        let (text, advice) = if self.target.contains(&ServerSignal::NoResponses) {
            (
                format!("nothing is {answered} any more, {waiting} requests wait"),
                format!(
                    "The target has not {answered} for much longer than it took before, while \
                     more and more requests wait for it."
                ),
            )
        } else if self.target.contains(&ServerSignal::InFlightLimit) && !waits_for_connections(f) {
            let text = match self.about.no_answers {
                true => format!("{waiting} requests wait to be read, more are not sent"),
                false => format!("{waiting} requests wait for answers, more are not sent"),
            };
            let slowly = format!("The target {answers} more slowly than requests are due");
            let advice = match f.waiting {
                Some(_) if self.some_waited => {
                    let (option, more) = self.how_to_get_more();
                    format!(
                        "{slowly}. Requests also wait for a {one}, and with a higher \
                         --max-in-flight, only more would. If the target should cope with more, \
                         they need more {several}{option}.{more}"
                    )
                }
                Some(_) => format!(
                    "{slowly}. If it should cope with more of them at the same time, raise \
                     --max-in-flight."
                ),
                None => format!(
                    "{slowly}, or there are too few {several} for them. With a higher \
                     --max-in-flight, more of them can wait."
                ),
            };
            (text, advice)
        } else if self.target.contains(&ServerSignal::SlowResponses) {
            let long = format!("The target takes long to {answer}");
            (
                format!("p99 is {} ms {}", fmt::ms(f.service.p99), of_target(f)),
                match f.waiting {
                    Some(_) => format!(
                        "{long}. This is without the time that requests waited in the client."
                    ),
                    _ => format!(
                        "{long}, or requests wait for a {one}, because there are too few. That \
                         is a part of this time."
                    ),
                },
            )
        } else {
            // What is not answered may still wait in the client, and an agent of another release
            // does not say how many do.
            let is_known = f.waiting.is_some() || !self.has_waited_long();
            let part = fmt::part(self.answers_only.filter(|_| is_known)?);
            let much =
                format!("More and more requests wait: the target gets more than it can {answer}");
            (
                format!("{answers} only {part} of the requests"),
                match f.waiting {
                    Some(_) => much + ".",
                    None => format!("{much}, or there are too few {several} for the rate."),
                },
            )
        };
        Some(self.problem(Side::Target, Word::Slow, text, &advice))
    }

    /// Whether too many requests started late. Among a few, one hiccup of the machine makes a
    /// tenth of them late, so there have to be as many as for the engine.
    fn are_late(&self) -> bool {
        let late = self.figures.late.unwrap_or_default();
        let requests = self.figures.done.unwrap_or_default() * self.interval;
        let enough = (requests / 2.0).ceil().clamp(3.0, 10.0);
        late > LATE && (late * requests).round() >= enough
    }

    /// For when no thread explains it.
    fn late(&self) -> Option<Problem> {
        let late = self.figures.late.unwrap_or_default();
        let (text, advice) = if self.client.contains(&ClientSignal::Backpressure) {
            let dropped = self.figures.failed(Kind::Dropped).unwrap_or_default();
            let dropped = fmt::per_sec(dropped.per_sec);
            (
                format!("too busy, drops {dropped} requests/s"),
                "Its workers were too far behind to take all requests. Use more cores or agents, \
                 or a lower rate.",
            )
        } else if self.client.contains(&ClientSignal::LateStarts) || self.are_late() {
            (
                format!("{} of the requests start late", fmt::part(late)),
                "They wait in the client before they are sent. Screen 3 shows where.",
            )
        } else {
            return None;
        };
        Some(self.problem(Side::Client, Word::Late, text, advice))
    }

    fn low(&self) -> Option<Problem> {
        let is_low = self.is_low || self.client.contains(&ClientSignal::TooFewRequests);
        let achieved = self.figures.achieved().filter(|_| is_low)?;
        Some(self.problem(
            Side::Load,
            Word::Low,
            format!("sends {} of what it should", fmt::part(achieved)),
            "Nothing else explains it. Screen 4 shows what became of the others.",
        ))
    }
}

fn gone(node: &Node, here: &Place) -> Problem {
    let error = node.error.as_deref();
    let (text, advice) = match node.state {
        State::Failed => (
            error.map_or("failed".into(), |error| format!("failed: {error}")),
            "It does not take part any more. Its log may say more.".into(),
        ),
        State::Silent => (
            match node.age {
                Some(age) => format!("no news for {}", seconds(age)),
                None => "no news".into(),
            },
            "Nobody knows what it does, so its part of the figures is missing. If that goes on, it \
             counts as lost, and the others take over its share."
                .into(),
        ),
        _ => (
            match node.age {
                Some(age) => format!("no answer for {}", seconds(age)),
                None => "no answer any more".into(),
            },
            format!(
                "{}It stops to send by itself, as every agent does without its leader. The others \
                 take over its share if they can. Look at the machine and its network. What is \
                 shown here is what it said last.",
                error.map_or(String::new(), |error| format!("{}. ", capital(error)))
            ),
        ),
    };
    let word = match node.state {
        State::Silent => Word::Silent,
        _ => Word::Lost,
    };
    Problem::new(here, Side::Client, word, text, advice)
}

fn of_node(node: &Node, now: &Snapshot, history: &History<Moment>, about: &About) -> Vec<Problem> {
    let here = Place::Node(node.name.clone());
    if matches!(node.state, State::Silent | State::Lost | State::Failed) {
        return vec![gone(node, &here)];
    }
    let mut problems = Vec::new();
    let common = common(node, &here, about.on_agents);
    // The timer thread is no worker, and one that is stuck is worse than late.
    let is_told = |thread: &&Thread| {
        let common = common.as_ref().map(Problem::word);
        thread.role == Role::Timer || Some(word_of_thread(thread)) != common
    };
    let others = node.threads.iter().filter(is_told);
    problems.extend(others.filter_map(|thread| of_thread(&node.name, thread)));
    problems.extend(common);
    let seen = Seen {
        about,
        place: &here,
        figures: &node.figures,
        interval: now.interval,
        target: &node.signals.target,
        client: &node.signals.client,
        answers_only: answers_only(about, now, history, &here),
        is_low: is_low(about, back_from(now, history), &here),
        some_waited: some_waited(back_from(now, history), &here),
        usage: usage(back_from(now, history), &here),
        too_few_files_on: (0, 1),
    };
    let has = |problems: &[Problem], word| problems.iter().any(|p: &Problem| p.word() == word);
    let is_stuck = seen.client.contains(&ClientSignal::UnresponsiveWorker);
    if is_stuck && !has(&problems, Word::Stuck) {
        problems.push(seen.problem(
            Side::Client,
            Word::Stuck,
            "a worker does not report".into(),
            "Most likely a call of a plugin has not returned.",
        ));
    }
    if !has(&problems, Word::Late) && !has(&problems, Word::Stuck) {
        problems.extend(seen.late());
    }
    let others = [
        seen.fails(),
        seen.fails_here(),
        seen.gives_up(),
        seen.slow(),
        seen.waits(),
    ];
    problems.extend(others.into_iter().flatten());
    if problems.is_empty() {
        problems.extend(seen.low());
    }
    problems
}

/// What the target got and answered in one interval.
struct Interval<'a> {
    figures: &'a Figures,
    sent: f64,
    done: f64,
}

/// The same for some of the latest intervals.
struct Stretch {
    got: f64,
    done: f64,
    /// So many more requests wait for it than before.
    missing: f64,
    /// So many of the intervals were not fine.
    behind_in: usize,
    /// How many are in flight before and after, if they are answered one day.
    late: f64,
    /// So many of them can come sooner or later than the others.
    in_turn: f64,
    /// So many can be missing by chance.
    by_chance: f64,
}

impl Stretch {
    /// The latest intervals come first. `secs` is how long each of them is.
    fn of(about: &About, latest: &[Interval], length: usize, secs: Secs) -> Option<Self> {
        let these = latest.get(..length)?;
        // Those sent at the end of an interval are always answered in the next one.
        let intervals = |ms: f64| (ms.min(SLOW_ANSWERS) / 1e3 / secs).ceil().max(1.0) as usize;
        let too_long = intervals(SLOW_ANSWERS);
        // If it has not answered anything, what is known from before.
        let time_in = |of: &Interval| of.figures.service.p90;
        let time = these.iter().filter_map(time_in).reduce(f64::max);
        let time = time.or_else(|| latest[length..].iter().find_map(time_in));
        let time = time.map_or(too_long, intervals);
        // It answers what was sent as long before as answers take. So it is always behind at the
        // start of a test, and while the rate rises.
        let sent = |of: &[Interval]| of.iter().map(|now| now.sent).sum::<f64>();
        let got = (0..=time).map(|i| Some(sent(latest.get(i..i + length)?)));
        let got = got.reduce(|least, got| Some(least?.min(got?))).flatten()?;
        let done = these.iter().map(|now| now.done).sum::<f64>();
        // While the rate rises, less than was sent in the same interval says nothing, and more
        // are in flight anyway.
        let asked = latest[0].figures.asked;
        let is_steady = latest.iter().all(|now| now.figures.asked == asked);
        let is_behind_in = |n: &usize| {
            let from = &latest[*n..];
            let time = || from.iter().find_map(time_in).map_or(too_long, intervals);
            let time = if is_steady { 0 } else { time() };
            let sent = from.iter().take(time + 1).map(|now| now.sent);
            from[0].done < ANSWERED * sent.fold(f64::INFINITY, f64::min)
        };
        // Those that wait for a connection are not sent. If nobody knows it, that is no number, and
        // `min` and `max` give the other one.
        let in_flight = |i: usize| {
            let figures = latest.get(i).map(|now| now.figures);
            let now =
                figures.and_then(|f| Some(f.in_flight?.saturating_sub(f.waiting.unwrap_or(0))));
            now.map_or(f64::NAN, |now| now as f64)
        };
        // What was behind before the target had caught up has nothing to do with now.
        let least = (0..=length).map(in_flight).fold(f64::NAN, f64::min);
        let few = least + 0.1 * (in_flight(0) - least);
        let caught_up = (0..length).find(|i| in_flight(*i) <= few);
        let since = 0..caught_up.unwrap_or(length);
        let behind_in = since.filter(is_behind_in).count();
        // If it answers many at once now and then, few are in flight right after that.
        let before = (length..=length + too_long).map(in_flight);
        let before = before.fold(f64::NAN, f64::max);
        let more = in_flight(0) - before;
        let is_exact = is_steady && !more.is_nan();
        let both = in_flight(0).max(0.0) + before.max(0.0);
        // If not all answers take the same time, some late ones say little. Those that are
        // never answered are always in flight, but which ones these are is not known before all
        // others have had their time.
        let late = these.iter().filter_map(|now| {
            let time = mean_at_most(&now.figures.service)?;
            Some(now.figures.sent? * time / 1e3)
        });
        let late = 2.0 * late.fold(f64::NAN, f64::max);
        let late = late.min(both);
        // If all answers take about the same time, they come in the order of the requests. Then
        // chance only decides about those that are next.
        let in_turn = these.iter().filter_map(|now| {
            let times = &now.figures.service;
            let differ = (times.p99? - times.p50?).max(0.0) / 1e3;
            Some(now.figures.sent? * (differ + secs))
        });
        let in_turn = in_turn.fold(f64::NAN, f64::max);
        let is_known = behind_in > too_long;
        Some(Self {
            got,
            done,
            missing: if is_exact { more } else { more.min(got - done) },
            behind_in,
            late,
            // In a short one, some of the others can be missing, too.
            in_turn: if length > too_long { in_turn } else { late },
            by_chance: by_chance(about, if is_known { late } else { both }),
        })
    }

    /// The part of the requests that it has answered.
    fn answered(&self) -> f64 {
        self.done / self.got
    }

    fn too_many(&self) -> f64 {
        (1.0 - ANSWERED) * self.got
    }

    fn is_behind(&self) -> bool {
        let is_too_little = self.answered() < ANSWERED;
        self.behind_in >= BEHIND_FOR && is_too_little && self.missing > self.by_chance
    }

    fn is_fine(&self) -> bool {
        self.missing <= 0.5 * self.too_many()
    }

    /// Whether more is answered than this part, and that is no chance. If it was, the target is
    /// soon called slow again.
    fn is_better_than(&self, answered: f64, about: &About) -> bool {
        let as_before = (1.0 - answered) * self.got;
        let late = self.late.min(self.in_turn);
        let by_chance = 0.7 * by_chance(about, late + answered * as_before);
        as_before - self.missing > by_chance
    }
}

/// The mean time is at most this, apart from the slowest hundredth: half of the answers take p50
/// at most, and so on. With p90 alone, it would be far more if most of them come soon.
fn mean_at_most(times: &Quantiles) -> Option<f64> {
    Some(0.5 * times.p50? + 0.4 * times.p90? + 0.1 * times.p99?)
}

/// The part of the requests that the target has answered lately, if that is too little.
fn answers_only(
    about: &About,
    now: &Snapshot,
    history: &History<Moment>,
    place: &Place,
) -> Option<f64> {
    let secs = now.interval.max(1e-3);
    let too_long = (SLOW_ANSWERS / 1e3 / secs).ceil() as usize;
    let latest = back_from(now, history).take(LOOKS_BACK + too_long);
    let latest = latest.map_while(|now| {
        let figures = figures_of(now, place)?;
        let (sent, done) = (figures.sent? * now.interval, figures.done? * now.interval);
        Some(Interval {
            figures,
            sent,
            done,
        })
    });
    let latest: Vec<_> = latest.collect();
    // What it did at quite another rate, or before a pause, is another question. But a rate that
    // climbs, or jumps all the time, is no reason to forget what was not answered.
    let asked = |i: usize| latest[i].figures.asked.unwrap_or(f64::NAN);
    let is_far = |a: usize, b: usize| asked(a) > 1.5 * asked(b) || asked(b) > 1.5 * asked(a);
    // That can be in the middle of an interval.
    let has_jumped = |i: &usize| (1..=2.min(*i)).any(|n| is_far(i - n, *i));
    let jumps = || (1..latest.len()).filter(has_jumped);
    let was_held = |i: &usize| {
        let mut before = *i..latest.len().min(i + HELD_FOR);
        before.all(|before| !is_far(before, *i))
    };
    let jump = jumps().next().unwrap_or(latest.len());
    let held = jumps().find(was_held).unwrap_or(latest.len());
    let same = if held - jump < HELD_FOR { jump } else { held };
    let lengths = BEHIND_FOR..=same.min(LOOKS_BACK);
    let all: Vec<_> = lengths
        .map_while(|length| Stretch::of(about, &latest, length, secs))
        .collect();
    let (since, behind) = all.split_at(all.iter().position(Stretch::is_behind)?);
    // It may cope again by now. The shortest one that can tell.
    let can_tell = |stretch: &&Stretch| stretch.too_many() >= by_chance(about, stretch.late);
    let lately = all.iter().find(can_tell).or(all.last())?;
    // Or one that says less, but more than what was before.
    let worst = behind.iter().map(Stretch::answered).fold(1.0, f64::min);
    let is_over = |now: &Stretch| now.is_fine() && now.is_better_than(worst, about);
    let copes = lately.is_fine() || since.iter().any(is_over);
    (!copes).then(|| behind[0].answered())
}

/// What is wrong now, worst first, and how each node is. Without the times.
pub fn find(about: &About, now: &Snapshot, history: &History<Moment>) -> (Vec<Problem>, Vec<Word>) {
    let nodes = now.nodes.iter();
    let of_nodes = nodes.map(|node| of_node(node, now, history, about));
    let of_nodes: Vec<_> = of_nodes.collect();
    let words = now.nodes.iter().zip(&of_nodes).map(|(node, problems)| {
        let is_known = node.figures.done.is_some() && node.state != State::Preparing;
        let otherwise = if is_known { Word::Ok } else { Word::Unknown };
        let worst = problems.iter().map(Problem::word).min();
        worst.unwrap_or(otherwise)
    });
    let words = words.collect();
    let mut problems: Vec<_> = of_nodes.into_iter().flatten().collect();
    if about.on_agents {
        join(about, now, history, &mut problems);
    }
    let notes = now.nodes.iter().flat_map(|node| {
        let place = Place::Node(node.name.clone());
        let notes = about.nodes.get(&node.name).map_or(&[][..], |n| &n.notes);
        notes.iter().map(move |note| {
            let advice = "This was said about the machine before the test.";
            let mut problem = Problem::new(&place, Side::Client, Word::Note, note, advice);
            problem.topic.note = note.clone();
            problem
        })
    });
    problems.extend(notes);
    problems.sort_by_key(Problem::word);
    (problems, words)
}

/// What most agents see is about what they have in common.
fn join(about: &About, now: &Snapshot, history: &History<Moment>, problems: &mut Vec<Problem>) {
    let takes_part = |node: &&Node| matches!(node.state, State::Running | State::Draining);
    let running = now.nodes.iter().filter(takes_part).count();
    let have_too_few_files = |node: &&Node| node.figures.too_few_files;
    let too_few_files = now.nodes.iter().filter(have_too_few_files).count();
    let test = Seen {
        about,
        place: &Place::Test,
        figures: &now.figures,
        interval: now.interval,
        target: &now.signals.target,
        client: &now.signals.client,
        answers_only: answers_only(about, now, history, &Place::Test),
        is_low: is_low(about, back_from(now, history), &Place::Test),
        some_waited: some_waited(back_from(now, history), &Place::Test),
        usage: usage(back_from(now, history), &Place::Test),
        too_few_files_on: (too_few_files, running),
    };
    let of_test = [
        (Side::Target, Word::Fails, test.fails()),
        (Side::Client, Word::Fails, test.fails_here()),
        (Side::Target, Word::Slow, test.slow()),
        (Side::Client, Word::Late, None),
        (Side::Load, Word::Fails, test.gives_up()),
        (Side::Load, Word::Waits, test.waits()),
    ];
    for (side, word, whole) in of_test {
        let same = |p: &Problem| p.topic.side == side && p.topic.word == word;
        let is_of_node = |p: &Problem| same(p) && matches!(p.place(), Place::Node(_));
        let count = problems.iter().filter(|p| is_of_node(p)).count();
        if running > 1 && count * 2 > running {
            let whole = match word {
                Word::Late => {
                    let first = problems.iter().find(|p| is_of_node(p));
                    let advice = first.map_or(String::new(), |p| {
                        format!("On {}, {}. {}", p.place().name(), p.text, p.advice)
                    });
                    let text = format!("{count} of {running} agents are too slow for the rate");
                    Some(Problem::new(&Place::Test, side, word, text, advice))
                }
                // They all have the same limit.
                Word::Waits => whole,
                _ => whole.map(|mut whole| {
                    whole.text += &format!(", seen by {count} of {running} agents");
                    whole.advice +=
                        " Most agents see it, so look for the reason at the target, or \
                                     on the way that they share.";
                    whole
                }),
            };
            if let Some(whole) = whole {
                for part in problems.iter_mut().filter(|p| is_of_node(p)) {
                    part.is_part = true;
                }
                problems.push(whole);
            }
        } else if !problems.iter().any(same) {
            // No agent is over the limit, but all together are.
            problems.extend(whole);
        } else if side == Side::Target && word == Word::Fails && count == 1 && running > 1 {
            for only in problems.iter_mut().filter(|p| is_of_node(p)) {
                only.advice += " The other agents do not see this, so look for the reason between \
                                this machine and the target.";
            }
        }
    }
    if !problems.iter().any(|p| p.word().is_trouble()) {
        problems.extend(test.low());
    }
}

#[cfg(test)]
mod tests {
    use netanvil_proto::watch::{
        Delays, Failed, Failures, Others, Phase, Quantiles, Signals, Time, User,
    };

    use super::*;

    fn thread(number: u16, cause: Option<Cause>) -> Thread {
        Thread {
            role: Role::Worker(number),
            cpus: Some((number + 2).to_string()),
            time: Some(Time {
                works: 0.41,
                waits: 0.52,
            }),
            others: None,
            silent: None,
            figures: Figures {
                in_flight: Some(1),
                ..Default::default()
            },
            cause,
        }
    }

    /// Sends and gets answers as it should.
    fn node(name: &str, causes: &[Option<Cause>]) -> Node {
        let threads = causes.iter().zip(0..);
        Node {
            name: name.into(),
            state: State::Running,
            age: Some(0.5),
            error: None,
            figures: figures(1_000.0, 0.0),
            signals: Signals::default(),
            threads: threads.map(|(cause, n)| thread(n, *cause)).collect(),
            busy: Vec::new(),
        }
    }

    fn figures(rate: f64, rejected: f64) -> Figures {
        let failed = Failed {
            per_sec: rejected,
            total: 1,
        };
        let all = Kind::ALL.iter().map(|&kind| match kind {
            Kind::Rejected => (kind, failed),
            _ => (kind, Failed::default()),
        });
        Figures {
            asked: Some(rate),
            sent: Some(rate),
            done: Some(rate),
            late: Some(0.0),
            failed: Some(all.collect::<Failures>()),
            ..Default::default()
        }
    }

    fn snapshot(nodes: Vec<Node>) -> Snapshot {
        Snapshot {
            number: 1,
            interval: 1.0,
            phase: Phase::Running,
            figures: figures(1_000.0 * nodes.len() as f64, 0.0),
            nodes,
            ..Default::default()
        }
    }

    /// How much was sent and answered in a second, and how long the answers took.
    type Second<T> = (f64, f64, T);

    trait Times {
        fn quantiles(self) -> Quantiles;
    }

    impl Times for Quantiles {
        fn quantiles(self) -> Quantiles {
            self
        }
    }

    /// All of them took the same time.
    impl Times for Option<f64> {
        fn quantiles(self) -> Quantiles {
            let (p50, p90, p99) = (self, self, self);
            Quantiles { p50, p90, p99 }
        }
    }

    /// In which of these seconds the target is called slow, because it answers too little. The
    /// leader can say that some were longer than what the agent has reported about.
    fn slow_in(
        seconds: impl IntoIterator<Item = Second<impl Times>>,
        interval: impl Fn(usize) -> Secs,
    ) -> Vec<bool> {
        let parts = answered_in(|sent| sent, seconds, interval);
        parts.iter().map(Option::is_some).collect()
    }

    /// The same with the part of the requests that the target has answered, in percent. What
    /// was sent is not always what was asked for.
    fn answered_in(
        asked: impl Fn(f64) -> f64,
        seconds: impl IntoIterator<Item = Second<impl Times>>,
        interval: impl Fn(usize) -> Secs,
    ) -> Vec<Option<f64>> {
        let mut history = History::new(200);
        let mut in_flight = 0.0;
        let seconds = seconds.into_iter().zip(1..);
        let seconds = seconds.map(|((sent, done, time), n)| {
            in_flight += sent - done;
            let mut now = snapshot(vec![node("a", &[None])]);
            now.interval = interval(n);
            let figures = &mut now.nodes[0].figures;
            (figures.asked, figures.sent) = (Some(asked(sent)), Some(sent));
            figures.done = Some(done);
            figures.service = time.quantiles();
            figures.in_flight = Some(in_flight as u64);
            let (problems, words) = find(&About::default(), &now, &history);
            let first = problems.first().map(|p| (p.word(), p.text.clone()));
            let moment = Moment {
                now,
                problems,
                hidden: Vec::new(),
                words,
                is_reduced: false,
            };
            history.push(moment, |_| 0);
            first.map(|(word, text)| {
                assert_eq!(word, Word::Slow);
                let part = text.strip_prefix("answers only ").expect(&text);
                let part = part.split('%').next().expect(&text);
                part.trim().parse().expect(&text)
            })
        });
        seconds.collect()
    }

    /// After how many of these seconds the target is called slow, because it answers too
    /// little.
    fn slow_after(seconds: impl IntoIterator<Item = Second<impl Times>>) -> Option<usize> {
        let seconds = slow_in(seconds, |_| 1.0);
        seconds.iter().position(|is_slow| *is_slow).map(|at| at + 1)
    }

    /// Place, word and text of all problems, and the words of the nodes.
    fn found(now: &Snapshot) -> (Vec<String>, Vec<Word>) {
        let about = About {
            on_agents: true,
            ..Default::default()
        };
        let (problems, words) = find(&about, now, &History::new(10));
        let problems = problems.iter().map(|p| {
            let place = match p.place() {
                Place::Test => "test".to_string(),
                Place::Node(name) => name.clone(),
                Place::Thread(name, role) => format!("{name}/{role}"),
            };
            let part = if p.is_part { " (part)" } else { "" };
            format!("{place} {} {}{part}", p.word().text(), p.text)
        });
        (problems.collect(), words)
    }

    const TAKEN: Option<Cause> = Some(Cause::CpuTaken(By::Programs));
    const FULL: Option<Cause> = Some(Cause::NoTimeLeft);

    #[test]
    fn a_cause_that_most_workers_have_is_one_of_their_machine() {
        let one = node("a", &[None, TAKEN, None, None]);
        let most = node("b", &[FULL, FULL, None, FULL]);
        // Most are in trouble, but not the same one.
        let mixed = node("c", &[FULL, TAKEN, Some(Cause::Silent), None]);
        let (problems, words) = found(&snapshot(vec![one, most, mixed]));
        assert_eq!(words, [Word::Late, Word::Late, Word::Stuck]);
        assert_eq!(
            problems,
            [
                "c/worker 2 STUCK has not reported for 0 s",
                "a/worker 1 LATE waits 52% of the time for CPU 3",
                "b LATE 3 of 4 workers have no time left",
                "c/worker 0 LATE has no time left, works 41%, waits 52%",
                "c/worker 1 LATE waits 52% of the time for CPU 3",
            ]
        );
    }

    /// The same if nobody looks at the agent, and only the threads in trouble are known.
    #[test]
    fn threads_that_are_not_shown_count_as_well() {
        let mut one = node("a", &[None, TAKEN, None, None]);
        one.threads.retain(|thread| thread.cause.is_some());
        one.busy = vec![Some(41); 4];
        let expected = ["a/worker 1 LATE waits 52% of the time for CPU 3"];
        assert_eq!(found(&snapshot(vec![one.clone()])).0, expected);
        one.busy.truncate(1);
        assert_eq!(found(&snapshot(vec![one])).0, expected);
        let mut most = node("b", &[FULL, FULL, None, FULL]);
        most.threads.retain(|thread| thread.cause.is_some());
        most.busy = vec![Some(100); 4];
        let expected = ["b LATE 3 of 4 workers have no time left"];
        assert_eq!(found(&snapshot(vec![most])).0, expected);
    }

    #[test]
    fn what_most_agents_have_is_said_once() {
        let mut nodes: Vec<_> = ["a", "b", "c", "d"]
            .map(|name| node(name, &[None, None]))
            .into();
        for node in &mut nodes[..3] {
            node.figures = figures(1_000.0, 200.0);
        }
        let mut now = snapshot(nodes);
        now.figures = figures(4_000.0, 600.0);
        let expected = [
            "a FAILS 20% of the requests: rejected (part)",
            "b FAILS 20% of the requests: rejected (part)",
            "c FAILS 20% of the requests: rejected (part)",
            "test FAILS 15% of the requests: rejected, seen by 3 of 4 agents",
        ];
        assert_eq!(found(&now).0, expected);
        // One of them alone is about its machine.
        now.nodes[0].figures = figures(1_000.0, 0.0);
        now.nodes[1].figures = figures(1_000.0, 0.0);
        now.figures = figures(4_000.0, 200.0);
        let about = About {
            on_agents: true,
            ..Default::default()
        };
        let (problems, _) = find(&about, &now, &History::new(10));
        assert_eq!(problems.len(), 1);
        assert!(problems[0].advice.contains("other agents do not see this"));
    }

    #[test]
    fn the_whole_can_be_over_a_limit_when_no_part_is() {
        let mut now = snapshot(vec![node("a", &[None]), node("b", &[None])]);
        now.signals.target = vec![ServerSignal::SlowResponses];
        now.figures.service.p99 = Some(6_000.0);
        assert_eq!(found(&now).0, ["test SLOW p99 is 6,000 ms from the start"]);
    }

    #[test]
    fn an_agent_that_is_gone_has_only_this_problem() {
        let mut lost = node("a", &[TAKEN, TAKEN]);
        lost.state = State::Lost;
        lost.age = Some(12.4);
        lost.figures = figures(1_000.0, 500.0);
        let mut failed = node("b", &[None]);
        failed.state = State::Failed;
        failed.error = Some("no such plugin".into());
        // Unknown is not zero.
        let mut silent = node("c", &[None]);
        (silent.state, silent.age) = (State::Lost, None);
        let (problems, words) = found(&snapshot(vec![lost, failed, silent]));
        assert_eq!(
            problems,
            [
                "a LOST no answer for 12 s",
                "b LOST failed: no such plugin",
                "c LOST no answer any more"
            ]
        );
        assert_eq!(words, [Word::Lost; 3]);
    }

    #[test]
    fn the_client_is_late_even_if_no_thread_says_why() {
        let mut late = node("a", &[None, None]);
        late.figures.late = Some(0.31);
        // This one drops, and the thread that did it is known.
        let mut busy = node("b", &[None, TAKEN]);
        busy.signals.client = vec![ClientSignal::Backpressure];
        let (problems, _) = found(&snapshot(vec![late, busy]));
        assert_eq!(
            problems,
            [
                "a LATE 31% of the requests start late",
                "b/worker 1 LATE waits 52% of the time for CPU 3",
            ]
        );
    }

    #[test]
    fn nothing_is_known_before_there_are_figures() {
        let mut loading = node("a", &[None]);
        loading.state = State::Preparing;
        loading.figures = Figures::default();
        let mut silent = node("b", &[None]);
        silent.figures = Figures::default();
        let (problems, words) = found(&snapshot(vec![loading, silent]));
        assert_eq!(problems, Vec::<String>::new());
        assert_eq!(words, [Word::Unknown, Word::Unknown]);
    }

    /// What waits in the client for a connection is not the fault of the target, or not
    /// certainly.
    #[test]
    fn a_wait_for_a_connection_is_told_from_a_slow_target() {
        // An answer takes 500 ms.
        let figures = |waiting: Option<u64>| Figures {
            sent: Some(200.0),
            done: Some(200.0),
            in_flight: Some(2_000),
            waiting,
            busy_connections: waiting.filter(|n| *n > 0).map(|_| 100),
            service: Quantiles {
                p99: Some(10_033.0),
                ..Default::default()
            },
            ..figures(400.0, 0.0)
        };
        let connections = About {
            needs: Needs::Connection,
            ..Default::default()
        };
        let told = |waiting, target: &[ServerSignal], client: &[ClientSignal]| {
            told_of(&connections, figures(waiting), target, client)
        };
        let slow = ServerSignal::SlowResponses;
        let (text, advice) = told(Some(1_900), &[], &[]);
        assert_eq!(text, "WAITS 1,900 of 2,000 requests wait for a connection");
        assert_eq!(
            advice,
            "All 100 connections are in use, and a request needs one for 500 ms on average. The \
             rate needs at least about 2 times as many (--max-connections), or a faster target."
        );
        let (text, _) = told(Some(1_900), &[ServerSignal::InFlightLimit], &[]);
        assert!(text.ends_with("connection, more are not sent"), "{text}");
        // The same, and some have waited for too long.
        let few = ClientSignal::TooFewConnections;
        let gives_up = |per_sec| {
            let failed = Failed { per_sec, total: 0 };
            Figures {
                failed: Some([(Kind::FailedHere, failed)].into_iter().collect()),
                ..figures(Some(1_900))
            }
        };
        let (text, same) = told_of(&connections, gives_up(20.0), &[], &[few]);
        assert_eq!(text, "FAILS too few connections for the requests that wait");
        // For the engine, there are also too few if requests wait for longer than the target
        // takes.
        assert_eq!(same, advice);
        let (text, _) = told_of(&connections, gives_up(5.0), &[], &[few]);
        assert_eq!(text, "WAITS 1,900 of 2,000 requests wait for a connection");
        let have_waited = Figures {
            delays: Some(Delays {
                connection: Some(730.0),
                ..Default::default()
            }),
            ..figures(Some(0))
        };
        let (text, _) = told_of(&connections, have_waited, &[], &[few]);
        let expected = "WAITS requests waited 730 ms for a connection, longer than for the target";
        assert_eq!(text, expected);
        assert_eq!(same, advice);
        // The rate was higher before.
        let lower = Figures {
            asked: Some(50.0),
            ..figures(Some(1_900))
        };
        let (text, advice) = told_of(&connections, lower, &[], &[]);
        assert_eq!(text, "WAITS 1,900 of 2,000 requests wait for a connection");
        assert_eq!(
            advice,
            "All 100 connections are in use, and a request needs one for 500 ms on average. \
             That is enough for the rate now. What still waits is from before, and gets less by \
             150 requests/s."
        );

        // Here, it is the target.
        let (text, _) = told(Some(1_900), &[ServerSignal::NoResponses], &[]);
        assert!(text.starts_with("SLOW nothing is answered"), "{text}");
        let (text, advice) = told(Some(0), &[slow], &[]);
        assert_eq!(text, "SLOW p99 is 10,033 ms at the target");
        assert!(advice.contains("without the time"), "{advice}");
        assert_eq!(told(Some(5), &[slow], &[]), (text, advice));
        // Here, nobody knows.
        let (text, advice) = told(None, &[slow], &[]);
        assert_eq!(text, "SLOW p99 is 10,033 ms from the start");
        let expected = "requests wait for a connection, because";
        assert!(advice.contains(expected), "{advice}");
        // With HTTP/2, what is counted is who waits for a connection.
        let http2 = About {
            needs: Needs::Stream,
            ..Default::default()
        };
        let (text, advice) = told_of(&http2, figures(Some(1_900)), &[], &[]);
        assert_eq!(text, "WAITS 1,900 of 2,000 requests wait for a connection");
        assert!(advice.contains("(--max-connections)"), "{advice}");
        let falls_behind = |waiting| {
            let (about, figures) = (About::default(), figures(waiting));
            let seen = Seen {
                answers_only: Some(0.8),
                ..seen(&about, &figures)
            };
            seen.slow().unwrap().advice
        };
        assert!(falls_behind(Some(0)).ends_with("gets more than it can answer."));
        assert!(falls_behind(None).contains("too few connections, sockets or streams"));
        // The same signal has two reasons, and one of them is not certain here.
        let both = [few, ClientSignal::Errors];
        let seen = |waiting, client: &[ClientSignal]| {
            let figures = figures(waiting);
            let seen = Seen {
                client,
                answers_only: Some(0.8),
                ..seen(&connections, &figures)
            };
            (seen.waits().is_some(), seen.slow().is_some())
        };
        assert_eq!(seen(Some(0), &[few]), (true, true));
        assert_eq!(seen(Some(0), &both), (false, true));
        // It may only seem that the target answers too little.
        assert_eq!(seen(None, &[few]), (true, false));
    }

    /// What is said about a test with these figures and nothing else, and what helps.
    fn told_of(
        about: &About,
        figures: Figures,
        target: &[ServerSignal],
        client: &[ClientSignal],
    ) -> (String, String) {
        let mut one = node("a", &[None]);
        one.figures = figures;
        one.signals.target = target.to_vec();
        one.signals.client = client.to_vec();
        let mut now = snapshot(vec![one]);
        now.interval = 3.0;
        let (problems, _) = find(about, &now, &History::new(10));
        let mut problems = problems.into_iter().map(|p| {
            let word = p.word().text();
            (format!("{word} {}", p.text), p.advice)
        });
        let first = problems.next().unwrap();
        assert_eq!(problems.next(), None);
        first
    }

    /// Without any trouble.
    fn seen<'a>(about: &'a About, figures: &'a Figures) -> Seen<'a> {
        Seen {
            about,
            place: &Place::Test,
            figures,
            interval: 1.0,
            target: &[],
            client: &[],
            answers_only: None,
            is_low: false,
            some_waited: false,
            usage: None,
            too_few_files_on: (0, 1),
        }
    }

    /// Requests do not wait for the same with each protocol, and what they wait for has not
    /// the same option.
    #[test]
    fn what_requests_wait_for_depends_on_the_protocol() {
        let waits = |needs, change: fn(&mut About, &mut Figures)| {
            let mut about = About {
                needs,
                ..Default::default()
            };
            let mut figures = Figures {
                asked: Some(400.0),
                sent: Some(200.0),
                done: Some(200.0),
                in_flight: Some(2_000),
                waiting: Some(1_900),
                busy_connections: Some(100),
                ..figures(400.0, 0.0)
            };
            change(&mut about, &mut figures);
            told_of(&about, figures, &[], &[])
        };
        let nothing = |_: &mut About, _: &mut Figures| ();
        let (text, advice) = waits(Needs::UdpSocket, nothing);
        assert_eq!(text, "WAITS 1,900 of 2,000 requests wait for a socket");
        assert_eq!(
            advice,
            "All 100 sockets are in use, and a request needs one for 500 ms on average. The rate \
             needs at least about 2 times as many (--udp-max-sockets), or a faster target."
        );
        let (text, advice) = waits(Needs::DnsSocket, nothing);
        assert_eq!(text, "WAITS 1,900 of 2,000 requests wait for a socket");
        assert!(!advice.contains("--udp") && !advice.contains("--max-conn"));
        assert!(advice.contains("(ulimit -n)"), "{advice}");
        // The option does not help if the machine does not allow more.
        let few_files = |_: &mut About, figures: &mut Figures| figures.too_few_files = true;
        let (_, advice) = waits(Needs::Connection, few_files);
        assert!(advice.contains("2 times as many, or a"), "{advice}");
        assert!(
            advice.contains("(ulimit -n) allows no more here"),
            "{advice}"
        );
        // Nobody knows for which of several targets they wait.
        let unknown = |_: &mut About, figures: &mut Figures| figures.busy_connections = None;
        let (text, advice) = waits(Needs::Connection, unknown);
        let expected = "WAITS 1,900 of 2,000 requests wait for a connection";
        assert_eq!(text, expected);
        assert_eq!(
            advice,
            "The target is slow or does not answer, or there are too few connections for the \
             rate (--max-connections)."
        );
        // Also if none is free, because one of them can hang.
        let several = |about: &mut About, _: &mut Figures| about.several_targets = true;
        let (_, advice) = waits(Needs::Connection, several);
        assert!(
            advice.ends_with(" A single one of the targets can be the reason."),
            "{advice}"
        );
    }

    /// The machine of one agent allows fewer connections than the test does.
    #[test]
    fn an_option_that_helps_only_some_agents_is_still_named() {
        let waits = |connections: u64, too_few_files| Figures {
            asked: Some(150.0),
            sent: Some(connections as f64),
            done: Some(connections as f64),
            in_flight: Some(1_000),
            waiting: Some(1_000 - connections),
            busy_connections: Some(connections),
            too_few_files,
            ..figures(150.0, 0.0)
        };
        let advice = |agents: [Figures; 2]| {
            let quantiles = Quantiles::default();
            let whole = Figures::sum(&[&agents[0], &agents[1]], quantiles, quantiles);
            let nodes = ["few", "many"].into_iter().zip(agents);
            let nodes = nodes.map(|(name, figures)| Node {
                figures,
                ..node(name, &[None])
            });
            let mut now = snapshot(nodes.collect());
            (now.figures, now.interval) = (whole, 10.0);
            let about = About {
                on_agents: true,
                needs: Needs::Connection,
                ..Default::default()
            };
            let (problems, _) = find(&about, &now, &History::new(10));
            let mut whole = problems.into_iter().filter(|p| *p.place() == Place::Test);
            let whole = whole.next().unwrap();
            assert_eq!(whole.word(), Word::Waits);
            whole.advice
        };
        assert_eq!(
            advice([waits(80, true), waits(100, false)]),
            "All 180 connections are in use, and a request needs one for 1,000 ms on average. The \
             rate needs at least about 1.7 times as many (--max-connections), or a faster target. \
             On 1 of 2 agents, the limit on open files (ulimit -n) allows no more."
        );
        assert!(advice([waits(80, true), waits(80, true)]).ends_with(
            "about 1.9 times as many, or a faster target. The limit on open files (ulimit -n) \
             allows no more here, whatever --max-connections says."
        ));
        assert!(advice([waits(100, false), waits(100, false)]).ends_with("or a faster target."));
    }

    /// Requests are given up after too long a wait, but not always for lack of a connection.
    #[test]
    fn who_gives_up_does_not_always_lack_connections() {
        let gives_up = |needs, waiting| {
            let failed = Failed {
                per_sec: 40.0,
                total: 0,
            };
            let about = About {
                needs,
                ..Default::default()
            };
            let figures = Figures {
                in_flight: Some(2_000),
                waiting,
                failed: Some([(Kind::FailedHere, failed)].into_iter().collect()),
                ..figures(400.0, 0.0)
            };
            told_of(&about, figures, &[], &[ClientSignal::TooFewConnections])
        };
        let (text, advice) = gives_up(Needs::Stream, None);
        assert_eq!(text, "FAILS too few streams for the requests that wait");
        assert!(advice.contains("The server says how many"), "{advice}");
        let (text, _) = gives_up(Needs::UdpSocket, Some(1_900));
        assert_eq!(text, "FAILS too few sockets for the requests that wait");
        // As they come near the limit of requests in flight.
        for (needs, waiting) in [(Needs::UdpSocket, Some(0)), (Needs::Nothing, Some(0))] {
            let (text, advice) = gives_up(needs, waiting);
            assert_eq!(
                text,
                "FAILS requests are given up, as too many wait for an answer"
            );
            assert!(advice.contains("--max-in-flight"), "{advice}");
        }
    }

    /// More requests at the same time do not help if there are no connections for them.
    #[test]
    fn at_the_limit_in_flight_it_matters_whether_requests_wait() {
        let figures = Figures {
            in_flight: Some(400),
            waiting: Some(0),
            ..figures(400.0, 0.0)
        };
        let advice = |needs, waiting, some_waited| {
            let about = About {
                needs,
                ..Default::default()
            };
            let figures = Figures {
                waiting,
                ..figures.clone()
            };
            let seen = Seen {
                target: &[ServerSignal::InFlightLimit],
                some_waited,
                ..seen(&about, &figures)
            };
            let problem = seen.slow().unwrap();
            let expected = "400 requests wait for answers, more are not sent";
            assert_eq!(problem.text, expected);
            problem.advice
        };
        let without = advice(Needs::Connection, Some(0), false);
        assert!(without.ends_with("raise --max-in-flight."), "{without}");
        let with = advice(Needs::Connection, Some(8), true);
        assert!(
            with.ends_with("they need more connections (--max-connections)."),
            "{with}"
        );
        let with = advice(Needs::UdpSocket, Some(8), true);
        assert!(with.contains("more sockets (--udp-max-sockets)."), "{with}");
        let unknown = advice(Needs::Stream, None, false);
        assert!(
            unknown.contains("there are too few streams for them"),
            "{unknown}"
        );
    }

    /// With 20 connections and up to 30 requests in flight, there are moments when none waits.
    #[test]
    fn it_does_not_matter_when_requests_waited_lately() {
        let mut history = History::new(50);
        let mut needs_connections = |in_flight: u64| {
            let mut one = node("a", &[None]);
            one.figures.in_flight = Some(in_flight);
            one.figures.waiting = Some(in_flight.saturating_sub(20));
            one.signals.target = vec![ServerSignal::InFlightLimit];
            let now = snapshot(vec![one]);
            let about = About {
                needs: Needs::Connection,
                ..Default::default()
            };
            let (problems, words) = find(&about, &now, &history);
            let advice = problems[0].advice.clone();
            let moment = Moment {
                now,
                problems,
                hidden: Vec::new(),
                words,
                is_reduced: false,
            };
            history.push(moment, |_| 0);
            assert_ne!(
                advice.contains("--max-connections"),
                advice.ends_with("raise --max-in-flight."),
                "{advice}"
            );
            advice.contains("--max-connections")
        };
        for in_flight in [28, 22, 30, 19, 20, 21, 17, 12] {
            assert!(needs_connections(in_flight), "{in_flight}");
        }
        // Somebody may have changed the targets, so that there are more of them.
        let later = [15; 5].map(needs_connections);
        assert_eq!(later, [true, true, false, false, false]);
    }

    /// A request is done as soon as it is written, so there is nothing to say about answers.
    #[test]
    fn without_answers_the_target_can_still_take_too_little() {
        let about = About {
            needs: Needs::Connection,
            no_answers: true,
            ..Default::default()
        };
        let figures = Figures {
            sent: Some(400.0),
            done: Some(100.0),
            in_flight: Some(900),
            waiting: Some(0),
            ..figures(400.0, 0.0)
        };
        let slow = |target: &[ServerSignal]| {
            let seen = Seen {
                target,
                answers_only: Some(0.25),
                ..seen(&about, &figures)
            };
            let problem = seen.slow().unwrap();
            assert!(!problem.text.contains("answer") && !problem.advice.contains("answer"));
            problem.text
        };
        assert_eq!(slow(&[]), "reads only 25% of the requests");
        assert_eq!(
            slow(&[ServerSignal::NoResponses]),
            "nothing is read any more, 900 requests wait"
        );
        assert_eq!(
            slow(&[ServerSignal::InFlightLimit]),
            "900 requests wait to be read, more are not sent"
        );
    }

    /// Among a few requests, a single one is a tenth of them.
    #[test]
    fn a_few_late_requests_are_no_trouble() {
        let is_late = |rate: f64, interval: Secs, late: f64| {
            let mut one = node("a", &[None]);
            (one.figures, one.figures.late) = (figures(rate, 0.0), Some(late));
            let mut now = snapshot(vec![one]);
            now.interval = interval;
            let (_, words) = find(&About::default(), &now, &History::new(10));
            words == [Word::Late]
        };
        assert!(!is_late(9.0, 1.0, 1.0 / 9.0) && !is_late(18.0, 1.0, 2.0 / 18.0));
        // It takes ten, or half of them, as for the engine.
        assert!(!is_late(18.0, 1.0, 8.0 / 18.0) && is_late(18.0, 1.0, 9.0 / 18.0));
        assert!(!is_late(4.0, 1.0, 2.0 / 4.0) && is_late(4.0, 1.0, 3.0 / 4.0));
        assert!(!is_late(1_000.0, 1.0, 0.09) && is_late(1_000.0, 1.0, 0.11));
        // What counts is how many there were, not how many in each second.
        assert!(is_late(9.0, 10.0, 0.12) && !is_late(9.0, 10.0, 0.08));
    }

    /// How long they need it does not follow from a single interval if answers come together.
    #[test]
    fn how_long_requests_need_a_connection() {
        // How many requests go out in each second.
        let time = |sent: &[u32], busy: &[Option<u64>]| {
            let seconds = sent.iter().zip(busy).map(|(sent, busy)| {
                let mut now = second(10.0, f64::from(*sent));
                now.figures.busy_connections = *busy;
                now
            });
            let seconds: Vec<_> = seconds.collect();
            let usage = usage(seconds.iter().rev(), &Place::Test)?;
            Some((usage.connections, usage.time().round()))
        };
        // Five connections, and each request needs one for 2.5 s.
        let bursts = [0, 5, 0, 5, 0, 0, 5, 0, 5, 0, 0, 5, 0, 5];
        let busy = [Some(5); 14];
        assert_eq!(time(&bursts[..11], &busy), None);
        assert_eq!(time(&bursts[..12], &busy), Some((5.0, 2_200.0)));
        assert_eq!(time(&bursts[..13], &busy), Some((5.0, 2_400.0)));
        // As soon as that is known, it does not matter how it was before.
        let faster = [0, 5, 10, 10, 10];
        assert_eq!(time(&faster, &busy), Some((5.0, 500.0)));
        // One of them was free, or there are more of them now.
        assert_eq!(time(&[10; 3], &[Some(5), Some(5), None]), None);
        assert_eq!(time(&[10; 3], &[Some(5), None, Some(5)]), None);
        assert_eq!(time(&[10; 3], &[Some(5), Some(5), Some(6)]), None);
        assert_eq!(time(&[], &[]), None);
    }

    /// The last requests that waited are answered when none waits any more.
    #[test]
    fn whoever_is_answered_may_have_waited_before() {
        // How many wait after each second, and how long the latest answers took.
        let have_waited = |waiting: &[u64], p99: f64| {
            let seconds = waiting.iter().zip(1..).map(|(waiting, at)| {
                let mut now = second(10.0, 10.0);
                now.at = f64::from(at);
                (now.figures.waiting, now.figures.in_flight) = (Some(*waiting), Some(waiting + 5));
                now.figures.response.p99 = Some(p99);
                now
            });
            let seconds: Vec<_> = seconds.collect();
            have_waited(seconds.iter().rev(), &Place::Test)
        };
        assert!(have_waited(&[0, 0, 50], 100.0) && !have_waited(&[0, 0, 0], 100.0));
        // They waited when the last second began.
        assert!(have_waited(&[50, 50, 0], 100.0) && !have_waited(&[50, 0, 0], 100.0));
        // They began to wait so long ago.
        assert!(have_waited(&[50, 0, 0, 0], 3_000.0));
        assert!(!have_waited(&[50, 0, 0, 0, 0, 0], 3_000.0));
    }

    /// Whether they had a connection is not known, unless nobody waits for one.
    #[test]
    fn what_ends_without_an_answer_may_never_have_been_sent() {
        let unsent = |needs, waiting, kind, per_sec, is_slow| {
            let about = About {
                needs,
                ..Default::default()
            };
            let failed = Failed { per_sec, total: 0 };
            let now = Snapshot {
                figures: Figures {
                    done: Some(1_000.0),
                    in_flight: Some(1_000),
                    waiting,
                    failed: Some([(kind, failed)].into_iter().collect()),
                    ..Default::default()
                },
                ..Default::default()
            };
            may_be_unsent(&about, [&now].into_iter(), &Place::Test, is_slow)
        };
        let (http, late) = (Needs::Connection, Kind::TimedOut);
        let some_do = Some("as some end unsent");
        assert_eq!(unsent(http, Some(900), late, 20.0, false), some_do);
        // That does not matter.
        assert_eq!(unsent(http, Some(900), late, 5.0, false), None);
        assert_eq!(unsent(http, Some(0), late, 1_000.0, true), None);
        // Those that were given up for lack of a connection count as not sent anyway. With
        // sockets, others that were sent are given up, too.
        let given_up = Kind::FailedHere;
        assert_eq!(unsent(http, Some(900), given_up, 20.0, false), None);
        let udp = Needs::UdpSocket;
        assert_eq!(unsent(udp, Some(900), given_up, 20.0, false), some_do);
        // Nobody knows how many wait for a stream. That matters if any may do.
        let some_may = Some("as some may wait unsent");
        let http2 = Needs::Stream;
        assert_eq!(unsent(http2, None, late, 20.0, false), some_may);
        assert_eq!(unsent(http2, None, late, 0.0, true), some_may);
        assert_eq!(unsent(http2, None, late, 0.0, false), None);
    }

    #[test]
    fn a_few_that_wait_are_chance() {
        let waits = |waiting, used| {
            waits_for_connections(&Figures {
                in_flight: Some(waiting + used),
                waiting: Some(waiting),
                ..Default::default()
            })
        };
        assert!(!waits(4, 1) && waits(5, 1));
        assert!(!waits(31, 100) && waits(32, 100));
        // Not worth a word.
        assert!(!waits(1_000, 10_000) && waits(1_200, 10_000));
        assert!(!waits(0, 0));
    }

    /// A second of a test.
    fn second(asked: f64, sent: f64) -> Snapshot {
        Snapshot {
            interval: 1.0,
            figures: Figures {
                asked: Some(asked),
                sent: Some(sent),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// The fewer requests, the more chance has to say, and the longer it takes to know.
    #[test]
    fn too_few_requests_are_told_from_chance() {
        // After how many seconds it is known that only this part is sent.
        let known_after = |asked: f64, part: f64| {
            let (fine, low) = (second(asked, asked), second(asked, asked * part));
            let is_low_after = |time| {
                let seconds = std::iter::repeat_n(&low, time).chain([&fine, &low]);
                is_low(&About::default(), seconds, &Place::Test)
            };
            (1..100).find(|time| is_low_after(*time))
        };
        assert_eq!(known_after(100_000.0, 0.97), Some(1));
        assert_eq!(known_after(1_000.0, 0.85), Some(1));
        assert_eq!(known_after(1_000.0, 0.95), Some(8));
        assert_eq!(known_after(50.0, 0.6), Some(2));
        assert_eq!(known_after(10.0, 0.0), Some(2));
        assert_eq!(known_after(1.0, 0.0), Some(15));
        // That can be chance for ever, and this is as good as all.
        assert_eq!(known_after(10.0, 0.9), None);
        assert_eq!(known_after(100_000.0, 0.995), None);
    }

    fn is_low_of(latest: &[&Snapshot]) -> bool {
        let latest = latest.iter().copied();
        is_low(&About::default(), latest, &Place::Test)
    }

    fn catches_up_of(latest: &[&Snapshot]) -> bool {
        let latest = latest.iter().copied();
        catches_up(&About::default(), latest, &Place::Test)
    }

    /// What waits for a connection has not been sent, and that is no chance.
    #[test]
    fn requests_that_are_known_to_wait_explain_a_low_rate() {
        // Nine of ten requests, after so many seconds.
        let is_low_after = |waiting, time| {
            let mut one = second(10.0, 9.0);
            (one.figures.in_flight, one.figures.waiting) = (Some(waiting + 5), Some(waiting));
            let fine = second(10.0, 10.0);
            is_low_of(&[&[&one].repeat(time)[..], &[&fine]].concat())
        };
        assert!(!is_low_after(0, 29));
        assert!(!is_low_after(50, 1) && is_low_after(50, 2));
    }

    /// If requests come at random times, there are often fewer than on average.
    #[test]
    fn random_arrivals_are_no_trouble() {
        let of = |is_random| {
            let about = About {
                is_random,
                ..Default::default()
            };
            // 4 standard deviations less, and as many more.
            let (less, more) = (second(400.0, 319.0), second(400.0, 520.0));
            let fine = second(400.0, 400.0);
            (
                is_low(&about, [&less, &fine].into_iter(), &Place::Test),
                catches_up(&about, [&more, &fine].into_iter(), &Place::Test),
            )
        };
        assert_eq!(of(false), (true, true));
        assert_eq!(of(true), (false, false));
    }

    #[test]
    fn it_is_over_as_soon_as_enough_is_sent_again() {
        let (low, enough) = (second(50.0, 30.0), second(50.0, 50.0));
        let is_low = |latest: &[&Snapshot]| is_low_of(latest);
        assert!(is_low(&[&low, &low, &low]));
        assert!(!is_low(&[&enough, &low, &low, &low]));
        // The figures of one interval are not known.
        assert!(!is_low(&[&Snapshot::default(), &low, &low]));
        assert!(!is_low(&[&low, &Snapshot::default(), &low]));
        assert!(!is_low(&[]));
    }

    /// The workers do not report at the very moment in which the rate changes.
    #[test]
    fn a_change_of_the_rate_is_no_trouble() {
        let (slow, fast) = (second(100.0, 100.0), second(1_000.0, 1_000.0));
        let rises = |sent| is_low_of(&[&second(1_000.0, sent), &slow]);
        assert!(!rises(560.0) && rises(400.0));
        let stays = |sent| is_low_of(&[&second(1_000.0, sent), &fast]);
        assert!(!stays(900.0) && stays(850.0));
        let after = |before: &Snapshot, sent| catches_up_of(&[&second(100.0, sent), before]);
        assert!(!after(&fast, 640.0) && after(&fast, 700.0));
        assert!(after(&slow, 200.0));
    }

    #[test]
    fn a_backlog_is_noticed_also_at_a_low_rate() {
        let catches_up = |latest: &[&Snapshot]| catches_up_of(latest);
        let (more, enough) = (second(4.0, 10.0), second(4.0, 4.0));
        assert!(!catches_up(&[&more, &enough]));
        assert!(catches_up(&[&more, &more, &more, &enough]));
        assert!(!catches_up(&[&enough, &more, &more, &more]));
        // Nothing at all is asked for while the test is paused.
        let paused = second(0.0, 10.0);
        assert!(catches_up(&[&paused]));
        assert!(!catches_up(&[&second(0.0, 0.0); 5]));
    }

    /// One interval with fewer answers says little, three in a row do not.
    #[test]
    fn a_target_that_falls_behind_is_slow() {
        let fine = (1_000.0, 1_000.0, Some(9.0));
        let behind = |p90| (1_000.0, 700.0, Some(p90));
        assert_eq!(slow_after([fine; 9]), None);
        assert_eq!(slow_after([fine, behind(9.0), behind(9.0), fine]), None);
        assert_eq!(
            slow_after([fine, behind(9.0), behind(9.0), behind(9.0)]),
            Some(4)
        );
        // It gets slower meanwhile.
        let slower = [900.0, 1_900.0, 2_900.0].map(behind);
        assert_eq!(slow_after([fine; 3].into_iter().chain(slower)), Some(6));
        // It answers nothing at all, and has never done so: nobody knows how long it takes.
        let nothing = (1_000.0, 0.0, None);
        assert_eq!(slow_after([fine, nothing, nothing, nothing]), Some(4));
        assert_eq!(slow_after([nothing; 7]), None);
        assert_eq!(slow_after([nothing; 8]), Some(8));
    }

    /// What a target gets and answers if it can work on only so many requests at a time, each
    /// for so many seconds on average, but on some far longer than on others. Some hang.
    fn answers_of(
        at_a_time: usize,
        secs: f64,
        rate: f64,
        length: usize,
        hangs: impl Fn(usize) -> bool,
    ) -> Vec<Second<Quantiles>> {
        let mut random = 1_u64;
        let mut free_at = vec![0.0_f64; at_a_time];
        let mut seconds = vec![(0.0, Vec::new()); length];
        for n in 0..(rate * length as f64) as usize {
            random = random.wrapping_mul(6_364_136_223_846_793_005);
            random = random.wrapping_add(1_442_695_040_888_963_407);
            let part = (random >> 11) as f64 / (1_u64 << 53) as f64;
            let begin = n as f64 / rate;
            seconds[begin as usize].0 += 1.0;
            if hangs(n) {
                continue;
            }
            let first = free_at.iter_mut().min_by(|a, b| a.total_cmp(b)).unwrap();
            let end = begin.max(*first) - secs * (1.0 - part).ln();
            *first = end;
            if let Some(second) = seconds.get_mut(end as usize) {
                second.1.push((end - begin) * 1e3);
            }
        }
        let seconds = seconds.into_iter().map(|(sent, mut times)| {
            times.sort_by(f64::total_cmp);
            let of = |percent: usize| {
                let most = (times.len() * percent).div_ceil(100);
                times.get(most.saturating_sub(1)).copied()
            };
            let (p50, p90, p99) = (of(50), of(90), of(99));
            (sent, times.len() as f64, Quantiles { p50, p90, p99 })
        });
        seconds.collect()
    }

    /// If answers take different times, there are fewer now and then. That says little if
    /// there are only a few.
    #[test]
    fn a_target_is_not_slow_by_chance() {
        for (secs, rate) in [(0.5, 5.0), (1.0, 5.0), (1.0, 10.0), (2.0, 20.0)] {
            let copes = answers_of(200, secs, rate, 3_000, |_| false);
            assert_eq!(slow_after(copes.clone()), None, "{secs} s, {rate}/s");
            // Now and then the report of another agent is late, so the interval is longer than
            // what this one has reported about.
            let slow = slow_in(copes, |n| if n % 6 == 0 { 2.0 } else { 1.0 });
            assert!(!slow.contains(&true), "late, {secs} s, {rate}/s");
        }
        // Each of these can do four fifths of the rate.
        for (secs, rate) in [(1.0, 5.0), (0.5, 10.0), (0.1, 50.0)] {
            let after = slow_after(answers_of(4, secs, rate, 60, |_| false));
            let after = after.unwrap_or(60);
            assert!(after < 30, "{secs} s, {rate}/s: after {after} s");
        }
    }

    /// With a higher rate, answers can take longer. That is no reason to call a target slow
    /// that answers all.
    #[test]
    fn a_target_can_need_more_time_with_a_higher_rate() {
        let twice = [(200.0, 1_500.0), (80.0, 1_500.0), (230.0, 2_450.0)];
        let twice = twice
            .map(|(done, time)| (400.0, done, Some(time)))
            .into_iter();
        let twice = twice.chain([(400.0, 400.0, Some(2_500.0)); 10]);
        let twice = [(200.0, 200.0, Some(1_500.0)); 10].into_iter().chain(twice);
        assert_eq!(slow_after(twice), None);
        // In each second, 10 more are asked for, and answers take 0.2 s longer.
        let rises = [8, 17, 23, 28, 37, 43, 49, 57, 63, 64, 79, 86, 89];
        let rises = (1..).zip(rises).map(|(t, done)| {
            let sent = f64::from(10 * t + 5);
            (sent, f64::from(done), Some(20.0 * sent))
        });
        assert_eq!(slow_after(rises), None);
        // Somebody doubles the rate every six seconds, and answers take twice as long then.
        let half = Some(500.0);
        let steps = [(50.0, 25.0, half)].into_iter();
        let steps = steps.chain([(50.0, 50.0, half); 5]);
        let steps = steps.chain([(100.0, 25.0, half)]);
        let steps = steps.chain([(100.0, 100.0, Some(1_000.0)); 5]);
        let steps = steps.chain([(200.0, 100.0, Some(1_000.0)), (200.0, 0.0, None)]);
        let steps = steps.chain([(200.0, 200.0, Some(2_000.0)); 4]);
        let steps = steps.chain([(400.0, 200.0, Some(2_000.0)); 2]);
        let steps = steps.chain([(400.0, 0.0, None); 2]);
        let steps = steps.chain([(400.0, 400.0, Some(4_000.0)); 10]);
        assert_eq!(slow_after(steps), None);
    }

    /// If requests come by chance, their number changes although the rate does not.
    #[test]
    fn a_number_that_changes_by_chance_is_no_new_rate() {
        let sent = [6, 9, 11, 4, 7, 5, 0, 3, 2, 3].into_iter().cycle();
        // Each fifth is never answered.
        let mut all = 0;
        let some_hang = sent.take(100).map(|sent| {
            let before = all / 5;
            all += sent;
            let done = sent - (all / 5 - before);
            let time = (done > 0).then_some(50.0);
            (f64::from(sent), f64::from(done), time)
        });
        let parts = answered_in(|_| 5.0, some_hang, |_| 1.0);
        assert_eq!(parts.iter().position(Option::is_some), Some(7));
        assert!(parts[7..].iter().all(Option::is_some));
    }

    /// It gets far more than it can do from the start, and what waits takes longer and longer.
    #[test]
    fn far_too_much_from_the_start_is_noticed_soon() {
        let of = |t: u32| (1_000.0, 200.0, Some(800.0 * f64::from(t)));
        assert_eq!(slow_after((1..10).map(of)), Some(8));
    }

    /// Answers that take between 2 and 4 s come one after the other in the first seconds.
    #[test]
    fn answers_that_take_some_seconds_are_awaited() {
        let first = [(0.0, None), (0.0, None), (250.0, Some(2_900.0))];
        let first = first.into_iter().chain([(750.0, Some(3_600.0))]);
        let later = [(1_000.0, Some(3_800.0)); 9];
        let all = first.chain(later).map(|(done, p90)| (1_000.0, done, p90));
        assert_eq!(slow_after(all), None);
    }

    /// It answers all, but many of them at once, and nothing between that.
    #[test]
    fn a_target_that_answers_now_and_then_is_not_slow() {
        for every in 2..=5 {
            let of = |t: u32| match t % every {
                0 => (
                    100.0,
                    100.0 * f64::from(every),
                    Some(900.0 * f64::from(every)),
                ),
                _ => (100.0, 0.0, None),
            };
            assert_eq!(slow_after((1..200).map(of)), None, "every {every} s");
        }
    }

    /// Two that are too short to say anything do not become one that is long enough.
    #[test]
    fn a_stop_does_not_count_for_the_next_one() {
        let (fine, nothing) = ((30.0, 30.0, Some(35.0)), (30.0, 0.0, None));
        // It has caught up in between, even if one request is still in flight.
        let caught_up = |more: f64| (30.0, 30.0 + more, Some(2_100.0));
        let stops = [nothing, caught_up(29.0), nothing, nothing, caught_up(61.0)];
        let stops = [fine; 3].into_iter().chain(stops);
        assert_eq!(slow_after(stops.chain([fine; 10])), None);
    }

    /// If nothing ends the requests that are never answered, they are in flight for ever. That
    /// there are always more is no chance.
    #[test]
    fn a_target_that_never_answers_some_stays_slow() {
        for rate in [5.0, 10.0, 50.0] {
            let slow = slow_in([(rate, 0.8 * rate, Some(50.0)); 600], |_| 1.0);
            let fine = slow.iter().take_while(|is_slow| !**is_slow).count();
            assert!(fine < 10, "{rate}/s: after {fine} s");
            let later = slow[fine..].iter().position(|is_slow| !is_slow);
            assert_eq!(later, None, "{rate}/s, after {fine} s");
        }
        // With few requests that take long, it takes a while to be certain. After that, some
        // seconds in which all are answered do not say that it is over.
        let done = [2.0, 2.0, 2.0, 1.0, 1.0].into_iter().cycle().take(600);
        let slow = slow_in(done.map(|done| (2.0, done, Some(4_000.0))), |_| 1.0);
        let fine = slow.iter().position(|is_slow| *is_slow);
        assert_eq!(fine, Some(43));
        assert!(slow[43..].iter().all(|is_slow| *is_slow));
    }

    /// If the others take some seconds, more or fewer of them are in flight by chance.
    #[test]
    fn that_some_are_never_answered_is_not_hidden_by_the_others() {
        // Most of them take 2 s, but some far longer.
        for (every, rate) in [(6, 10.0), (8, 20.0)] {
            let slow = slow_in(answers_of(500, 2.0, rate, 600, |n| n % every == 0), |_| 1.0);
            let fine = slow.iter().take_while(|is_slow| !**is_slow).count();
            assert!(fine < 25, "{rate}/s: after {fine} s");
            assert!(!slow[fine..].contains(&false), "{rate}/s: {slow:?}");
        }
        // All of them take 4 s, and in four seconds, a fifth more is sent, or less.
        let mut sent_before = 0;
        let mut waiting = std::collections::VecDeque::from([0; 4]);
        let some_hang = (0..200).map(|t| {
            let sent = [10, 12, 8][t / 4 % 3];
            let hang = (sent_before + sent) / 6 - sent_before / 6;
            sent_before += sent;
            waiting.push_back(sent - hang);
            let done = waiting.pop_front().unwrap();
            let time = (done > 0).then_some(4_000.0);
            (f64::from(sent), f64::from(done), time)
        });
        let parts = answered_in(|_| 10.0, some_hang, |_| 1.0);
        assert_eq!(parts.iter().position(Option::is_some), Some(26));
        assert!(parts[26..].iter().all(Option::is_some), "{parts:?}");
    }

    /// The numbers of requests in flight before and now can both be a bit off.
    #[test]
    fn many_in_flight_can_become_some_more_by_chance() {
        let time = Some(2_000.0);
        let seconds = [(100.0, 0.0, None); 2].into_iter();
        let seconds = seconds.chain([(100.0, 100.0, time); 20]);
        let more = |done: f64| {
            let seconds = seconds.clone().chain([(100.0, done, time); 3]);
            slow_after(seconds.chain([(100.0, 100.0, time); 20]))
        };
        // They were 200, and are 254, 257 and 260 now.
        assert_eq!([82.0, 81.0, 80.0].map(more), [None; 3]);
        assert_eq!(more(70.0), Some(25));
    }

    #[test]
    fn the_mean_is_not_much_less_than_its_limit() {
        let of = |[p50, p90, p99]: [f64; 3]| {
            let [p50, p90, p99] = [p50, p90, p99].map(Some);
            mean_at_most(&Quantiles { p50, p90, p99 }).unwrap()
        };
        assert_eq!(of([50.0; 3]), 50.0);
        // Exponential, with a mean of 1 s.
        let part = |p: f64| -1_000.0 * (1.0 - p).ln();
        let most = of([0.5, 0.9, 0.99].map(part));
        assert!((1_000.0..2_000.0).contains(&most), "{most}");
        assert_eq!(mean_at_most(&Quantiles::default()), None);
    }

    /// It has not answered anything, and now it answers all but some.
    #[test]
    fn a_target_that_only_does_better_is_still_slow() {
        for rate in [5.0, 50.0] {
            let time = Some(50.0);
            let seconds = [(rate, rate, time); 10].into_iter();
            let seconds = seconds.chain([(rate, 0.0, None); 30]);
            let seconds = seconds.chain([(rate, 0.8 * rate, time); 100]);
            let parts = answered_in(|sent| sent, seconds, |_| 1.0);
            assert!(parts[20..].iter().all(Option::is_some), "{rate}/s");
            // Only the latest intervals count that say enough.
            assert_eq!((parts[35], parts[139]), (Some(0.0), Some(80.0)), "{rate}/s");
        }
    }

    /// A target that copes again is no longer slow, also if those that it has not answered are
    /// still in flight.
    #[test]
    fn it_is_over_if_the_target_answers_all_again() {
        let ends_after = |rate: f64, then: f64| {
            let time = Some(50.0);
            let slow = [(rate, 0.8 * rate, time); 40].into_iter();
            let seconds = slow_in(slow.chain([(then, then, time); 40]), |_| 1.0);
            assert!(seconds[39] && !seconds[79]);
            seconds[40..].iter().position(|is_slow| !is_slow)
        };
        assert_eq!(ends_after(50.0, 50.0), Some(2));
        // A few answers say less.
        assert_eq!(ends_after(5.0, 5.0), Some(5));
        // More, if there were none before.
        for rate in [1.0, 5.0] {
            let fine = (rate, rate, Some(50.0));
            let seconds = [fine; 10].into_iter().chain([(rate, 0.0, None); 30]);
            let seconds = slow_in(seconds.chain([fine; 30]), |_| 1.0);
            assert!(seconds[39]);
            let over = seconds[40..].iter().position(|is_slow| !is_slow);
            assert_eq!(over, Some(2), "{rate}/s");
        }
        // Each second one was not answered.
        let fine = (1.0, 1.0, Some(50.0));
        let half = [fine, (1.0, 0.0, None)].into_iter().cycle().take(40);
        let slow = slow_in(half.chain([fine; 40]), |_| 1.0);
        assert_eq!(slow[40..].iter().position(|is_slow| !is_slow), Some(13));
        // It gets far less, or nothing.
        assert_eq!(ends_after(50.0, 5.0), Some(0));
        assert_eq!(ends_after(50.0, 0.0), Some(0));
        // It takes longer, but answers all.
        for (rate, slow) in [(30.0, 12..=14), (5.0, 12..=17)] {
            let fine = [(rate, rate, Some(50.0)); 9].into_iter();
            let longer = fine.chain([(rate, 0.0, None); 3]);
            let longer = longer.chain([(rate, rate, Some(3_000.0)); 50]);
            let seconds = (1..).zip(slow_in(longer, |_| 1.0));
            let seconds = seconds.filter_map(|(second, is_slow)| is_slow.then_some(second));
            assert!(seconds.eq(slow), "{rate}/s");
        }
    }

    /// Somebody lets it recover, and wants to know whether it copes now.
    #[test]
    fn what_was_before_a_pause_does_not_count() {
        // It begins and ends in the middle of a second.
        for (meanwhile, between) in [(0.0, 5.0), (2.0, 6.0), (6.0, 8.0)] {
            let time = Some(2_000.0);
            let some_hang = [(10.0, 8.0, time); 30].into_iter();
            let pause = some_hang.chain([(between, 8.0, time)]);
            let pause = pause.chain([(meanwhile, meanwhile, time); 10]);
            let pause = pause.chain([(between, meanwhile, time)]);
            let answers = |then: f64| {
                let begins = pause.clone().chain([(10.0, meanwhile, time); 2]);
                let slow = slow_in(begins.chain([(10.0, then, time); 30]), |_| 1.0);
                assert!(slow[29], "before the pause");
                slow[31..].iter().position(|is_slow| *is_slow)
            };
            assert_eq!(answers(10.0), None, "{meanwhile}/s in the pause");
            // It does not.
            let again = answers(8.0).unwrap();
            assert!((20..=25).contains(&again), "{meanwhile}/s: {again}");
        }
    }

    /// A tenth more in each second is a lot more after some seconds. What hangs from before
    /// must not hide what comes later.
    #[test]
    fn a_rate_that_climbs_does_not_hide_what_is_not_answered() {
        let rates = (0..66).map(|n| (50.0 * 1.1_f64.powi(n % 22)).round());
        let slow = |part: f64| {
            let seconds = rates.clone();
            let seconds = seconds.map(|n| (n, (part * n).round(), Some(50.0)));
            slow_in(seconds, |_| 1.0)
        };
        for time in slow(0.8).chunks(22) {
            assert!(!time[7..].contains(&false), "{time:?}");
        }
        assert!(!slow(1.0).contains(&true));
    }

    /// None of the rates is there for long enough to say something about it.
    #[test]
    fn a_rate_that_jumps_all_the_time_does_not_hide_what_is_not_answered() {
        for length in [1, 2, 3, 5] {
            let slow = |part: f64| {
                let rates = (0..60).map(|n| [80.0, 125.0][n / length % 2]);
                let seconds = rates.map(|n| (n, (part * n).round(), Some(50.0)));
                slow_in(seconds, |_| 1.0)
            };
            let half = slow(0.5);
            assert!(!half[12..].contains(&false), "{length} s each: {half:?}");
            assert!(!slow(1.0).contains(&true), "{length} s each");
        }
    }

    /// For 2 s, it gets ten times as much, and needs 4.6 s for that instead of half a second.
    #[test]
    fn the_answers_to_a_peak_may_take_longer() {
        let (fine, slow) = (Some(500.0), Some(4_600.0));
        let peak = [(500.0, 25.0, fine), (500.0, 0.0, None)].into_iter();
        let peak = peak.chain([(50.0, 25.0, fine), (50.0, 50.0, fine)]);
        let peak = peak.chain([425.0, 550.0, 175.0].map(|done| (50.0, done, slow)));
        let peak: Vec<_> = peak.chain([(50.0, 50.0, fine); 13]).collect();
        let peaks = std::iter::repeat_n(peak, 4).flatten();
        let before = [(50.0, 50.0, fine); 13].into_iter();
        assert_eq!(slow_after(before.chain(peaks)), None);
    }

    /// Two fifths take 4 s, and until then, nobody knows whether they are answered.
    #[test]
    fn that_some_answers_take_longer_is_known_when_they_come() {
        let first = [(30.0, 18.0, Some(50.0)); 4].into_iter();
        let slow = slow_in(first.chain([(30.0, 30.0, Some(4_000.0)); 40]), |_| 1.0);
        let slow: Vec<_> = (1..).zip(slow).filter(|(_, slow)| *slow).collect();
        assert_eq!(slow, [(4, true)]);
        // If there are only a few, nobody can tell before that.
        let fine = (5.0, 5.0, Some(20.0));
        let some = [(5.0, 4.0, Some(20.0)); 3].into_iter().chain([fine]);
        let some = some.chain([(5.0, 6.0, Some(4_500.0)); 3]);
        let often = std::iter::repeat_n(some.chain([fine; 10]).collect::<Vec<_>>(), 5);
        assert_eq!(
            slow_after([fine; 10].into_iter().chain(often.flatten())),
            None
        );
    }

    /// If its answers take 2 s, it answers what was sent 2 s before.
    #[test]
    fn answers_are_behind_while_the_rate_rises() {
        let rises = |t: f64| 100.0 * t.max(0.0);
        let copes = (1..40)
            .map(f64::from)
            .map(|t| (rises(t), rises(t - 2.0), Some(2_000.0)));
        assert_eq!(slow_after(copes), None);
        // From 12 s on, it gets more than it can answer, and what waits for that takes longer.
        let is_full = (1..40).map(f64::from).map(|t| {
            let done = rises(t - 2.0).min(1_000.0);
            let time = 2_000.0 + 250.0 * (t - 12.0).max(0.0);
            (rises(t), done, Some(time))
        });
        assert_eq!(slow_after(is_full), Some(17));
        // The same with a single step.
        let step = |capacity: f64| {
            let of = |t: i32| -> f64 {
                if t < 5 {
                    500.0
                } else {
                    1_000.0
                }
            };
            (1..20).map(move |t| (of(t), of(t - 2).min(capacity), Some(2_000.0)))
        };
        assert_eq!(slow_after(step(1_000.0)), None);
        assert_eq!(slow_after(step(500.0)), Some(9));
    }

    #[test]
    fn who_takes_the_cpu_decides_what_helps() {
        let mut thread = thread(3, None);
        let mut told = |by, users: &[(&str, f64)]| {
            thread.cause = Some(Cause::CpuTaken(by));
            let users = users.iter().map(|(name, part)| User {
                name: name.to_string(),
                part: *part,
            });
            thread.others = Some(Others {
                interrupts: 0.44,
                stolen: 0.33,
                users: users.collect(),
                ..Default::default()
            });
            let problem = of_thread("a", &thread).unwrap();
            (problem.text, problem.advice)
        };
        let (text, advice) = told(By::Programs, &[("postgres (pid 8)", 0.4), ("sshd", 0.1)]);
        assert_eq!(text, "waits 52% of the time for CPU 5: postgres (pid 8)");
        assert!(advice.contains("Postgres (pid 8) takes 40% of it. Keep others off CPU 5"));
        let (_, advice) = told(By::Programs, &[("worker 1 of this test", 0.4)]);
        assert!(advice.contains("use fewer workers (--cores)"), "{advice}");
        let (_, advice) = told(By::Interrupts, &[]);
        assert!(advice.contains("other CPUs than CPU 5"), "{advice}");
        let (text, advice) = told(By::Quota, &[]);
        assert_eq!(text, "had to stop: its CPU time is used up");
        assert!(advice.contains("container"), "{advice}");
        let (text, _) = told(By::Unknown, &[]);
        assert_eq!(text, "waits 52% of the time for CPU 5");
        // Interrupts do not make a thread wait in line, they stop it.
        thread.time = Some(Time {
            works: 0.5,
            waits: 0.01,
        });
        thread.cause = Some(Cause::CpuTaken(By::Hypervisor));
        let problem = of_thread("a", &thread).unwrap();
        assert_eq!(problem.text, "the hypervisor took 33% of CPU 5");
    }

    #[test]
    fn several_cpus_are_named_as_such() {
        let mut thread = thread(0, None);
        assert_eq!(cpus_of(&thread), "CPU 2");
        thread.cpus = Some("0-3,8".into());
        assert_eq!(cpus_of(&thread), "CPUs 0-3,8");
        thread.cpus = None;
        assert_eq!(cpus_of(&thread), "a CPU");
    }
}
