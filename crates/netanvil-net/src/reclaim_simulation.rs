//! The decisions of [`Waiting`] in a client with too few sockets, with a virtual
//! clock. So thousands of seconds of all kinds of timing take no time.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};

use rand::rngs::SmallRng;
use rand::{Rng, SeedableRng};

use super::*;

/// Which requests the server treats differently, once it does.
#[derive(Clone, Copy, Debug)]
enum Special {
    /// Every so many that arrive.
    Every(u64),
    /// Each with this probability.
    Share(f64),
}

/// More requests than the sockets allow. By default, those of the tests with a
/// real server, but for longer.
#[derive(Clone, Copy, Debug)]
struct Case {
    interval: Duration,
    sockets: usize,
    timeout: Duration,
    loss_timeout: Duration,
    /// How long after the start the server answers nothing.
    outage: (Duration, Duration),
    /// How many requests per second the server can answer, and how many at once.
    /// It drops the others.
    capacity: (f64, f64),
    special: Special,
    /// `None`: they are lost.
    special_delay: Option<Duration>,
    /// The same for all others.
    delay: Duration,
    /// Replies take up to this much longer.
    jitter: Duration,
    changes_at: Duration,
    /// From then on, `special` and `lost` are counted.
    judged_from: Duration,
    end: Duration,
    seed: u64,
}

const CASE: Case = Case {
    interval: Duration::from_micros(667),
    sockets: 16,
    timeout: Duration::from_millis(800),
    loss_timeout: Duration::from_secs(10),
    outage: (Duration::ZERO, Duration::ZERO),
    capacity: (f64::INFINITY, 1.0),
    special: Special::Every(5),
    special_delay: Some(Duration::from_millis(300)),
    delay: Duration::from_millis(20),
    jitter: Duration::from_micros(200),
    changes_at: Duration::from_secs(2),
    judged_from: Duration::from_secs(10),
    end: Duration::from_secs(12),
    seed: 0,
};

#[derive(Debug, Default)]
struct Outcome {
    special: u64,
    answered: u64,
    lost: u64,
    given_up: u64,
    turned_away: u64,
    /// How long after the change the client knew how long replies can take.
    noticed_after: Option<Duration>,
}

/// The numbers are those of requests, in the order they were due.
#[derive(PartialEq, Eq, PartialOrd, Ord, Clone, Copy)]
enum Event {
    Due,
    Answered(u64),
    TimedOut(u64),
    /// It is still waiting for a socket.
    LooksAgain(u64),
    WaitedTooLong(u64),
}

/// A request that was sent.
struct Sent<'a> {
    due: Instant,
    at: Instant,
    had_to_queue: bool,
    had_enough_time: bool,
    give_up: GiveUp<'a>,
}

/// Does what [`UdpSockets`](crate::UdpSockets) and the executors do.
struct Simulation<'a> {
    case: Case,
    start: Instant,
    reclaimer: &'a Reclaimer,
    waiting: &'a Rc<Waiting>,
    rng: SmallRng,
    events: BinaryHeap<Reverse<(Instant, u64, Event)>>,
    events_so_far: u64,
    due_so_far: u64,
    sent_so_far: u64,
    in_flight: BTreeMap<u64, Sent<'a>>,
    /// The requests that wait for a socket, and when they were due.
    queue: VecDeque<(u64, Instant)>,
    newest_next: bool,
    /// How many requests the server could answer at that time.
    tokens: (f64, Instant),
    outcome: Outcome,
}

impl<'a> Simulation<'a> {
    fn at(&mut self, at: Instant, event: Event) {
        self.events_so_far += 1;
        self.events.push(Reverse((at, self.events_so_far, event)));
    }

    fn is_judged(&self, now: Instant) -> bool {
        now >= self.start + self.case.judged_from
    }

    fn run(&mut self) {
        self.at(self.start, Event::Due);
        while let Some(Reverse((now, _, event))) = self.events.pop() {
            match event {
                Event::Due => self.due(now),
                Event::Answered(id) => self.answered(id, now),
                Event::TimedOut(id) => self.timed_out(id, now),
                Event::LooksAgain(id) if self.queued_at(id).is_some() => self.reclaim(now),
                Event::LooksAgain(_) => {}
                Event::WaitedTooLong(id) => self.leave_queue(id),
            }
            self.serve(now);
        }
    }

    fn queued_at(&self, id: u64) -> Option<usize> {
        self.queue.binary_search_by_key(&id, |(id, _)| *id).ok()
    }

    fn leave_queue(&mut self, id: u64) {
        if let Some(at) = self.queued_at(id) {
            self.queue.remove(at);
        }
    }

    fn due(&mut self, now: Instant) {
        let Case {
            interval,
            timeout,
            loss_timeout,
            ..
        } = self.case;
        if now + interval < self.start + self.case.end {
            self.at(now + interval, Event::Due);
        }
        let id = self.due_so_far;
        self.due_so_far += 1;
        self.at(now + timeout, Event::TimedOut(id));
        if self.in_flight.len() < self.case.sockets {
            return self.send(id, now, false, now);
        }
        self.queue.push_back((id, now));
        self.newest_next |= self.waiting.replies.is_first_try(timeout, now);
        self.reclaim(now);
        self.at(now + loss_timeout, Event::LooksAgain(id));
        self.at(now + 2 * loss_timeout, Event::WaitedTooLong(id));
    }

    fn send(&mut self, id: u64, due: Instant, had_to_queue: bool, now: Instant) {
        let give_up = self.reclaimer.sent_at(self.waiting, now);
        let sent = Sent {
            due,
            at: now,
            had_to_queue,
            had_enough_time: self.waiting.replies.longest_wait().is_some(),
            give_up,
        };
        self.in_flight.insert(id, sent);
        let index = self.sent_so_far;
        self.sent_so_far += 1;
        let (per_second, burst) = self.case.capacity;
        let (tokens, since) = self.tokens;
        let tokens = burst.min(tokens + (now - since).as_secs_f64() * per_second);
        self.tokens = ((tokens - 1.0).max(0.0), now);
        if tokens < 1.0 {
            return;
        }
        let (from, to) = self.case.outage;
        if (self.start + from..self.start + to).contains(&now) {
            return;
        }
        let has_changed = now >= self.start + self.case.changes_at;
        let is_special = has_changed
            && match self.case.special {
                Special::Every(n) => index.is_multiple_of(n),
                Special::Share(share) => self.rng.gen_bool(share),
            };
        self.outcome.special += u64::from(is_special && self.is_judged(now));
        let delay = match is_special {
            true => self.case.special_delay,
            false if has_changed => Some(self.case.delay),
            false => Some(CASE.delay),
        };
        let jitter = self.case.jitter.mul_f64(self.rng.gen());
        if let Some(delay) = delay {
            self.at(now + delay + jitter, Event::Answered(id));
        }
    }

    fn answered(&mut self, id: u64, now: Instant) {
        let Some(sent) = self.in_flight.remove(&id) else {
            return;
        };
        sent.give_up.answered_at(now);
        self.outcome.answered += u64::from(self.is_judged(now));
        let slowest = self.case.special_delay.max(Some(self.case.delay));
        let longest = self.waiting.replies.longest_wait();
        if longest >= slowest && self.outcome.noticed_after.is_none() {
            let after = (now - self.start).saturating_sub(self.case.changes_at);
            self.outcome.noticed_after = Some(after);
        }
        self.serve(now);
        self.reclaim(now);
    }

    fn timed_out(&mut self, id: u64, now: Instant) {
        let Some(sent) = self.in_flight.remove(&id) else {
            return self.leave_queue(id);
        };
        debug_assert_eq!(now, sent.due + self.case.timeout);
        let timeout = self.case.timeout;
        let has_lost = || {
            let replies = &self.waiting.replies;
            replies.is_dead(timeout, now)
                || replies.has_lost(sent.at, sent.had_enough_time, timeout, now)
        };
        let is_lost = !sent.had_to_queue || has_lost();
        self.outcome.lost += u64::from(is_lost && self.is_judged(now));
    }

    fn reclaim(&mut self, now: Instant) {
        self.reclaimer.reclaim_at(self.queue.len(), now);
        let before = self.in_flight.len();
        if self.reclaimer.giving_up.get() > 0 {
            self.in_flight
                .retain(|_, sent| sent.give_up.told.is_pending());
        }
        let given_up = (before - self.in_flight.len()) as u64;
        self.outcome.given_up += if self.is_judged(now) { given_up } else { 0 };
    }

    /// Give the free sockets to those that wait for one.
    fn serve(&mut self, now: Instant) {
        let timeout = self.case.timeout;
        while self.in_flight.len() < self.case.sockets {
            let next = match std::mem::take(&mut self.newest_next) {
                true => self.queue.pop_back(),
                false => self.queue.pop_front(),
            };
            let Some((id, due)) = next else {
                return;
            };
            let has_time = now - due + self.waiting.replies.time_to_reply(timeout) <= timeout;
            let turned_away = has_time && self.waiting.turns_away(due);
            self.outcome.turned_away += u64::from(turned_away);
            if has_time && !turned_away {
                self.newest_next = self.waiting.replies.selects_sample(timeout, now);
                self.send(id, due, true, now);
            }
        }
    }
}

fn simulate(case: Case) -> Outcome {
    let reclaimer = Reclaimer::new(case.loss_timeout);
    let waiting = Rc::new(Waiting {
        replies: Rc::new(ReplyTimes::with_seed(!case.seed)),
        ..Waiting::default()
    });
    let target = SocketAddr::from(([127, 0, 0, 1], 9));
    reclaimer
        .targets
        .borrow_mut()
        .insert(target, waiting.clone());
    let start = Instant::now();
    let mut simulation = Simulation {
        case,
        start,
        reclaimer: &reclaimer,
        waiting: &waiting,
        rng: SmallRng::seed_from_u64(case.seed),
        events: BinaryHeap::new(),
        events_so_far: 0,
        due_so_far: 0,
        sent_so_far: 0,
        in_flight: BTreeMap::new(),
        tokens: (case.capacity.1, start),
        queue: VecDeque::new(),
        newest_next: false,
        outcome: Outcome::default(),
    };
    simulation.run();
    simulation.outcome
}

/// All kinds of intervals and timing.
fn cases() -> impl Iterator<Item = Case> {
    let special = (2..=10).map(Special::Every).chain([Special::Share(0.2)]);
    special.flat_map(|special| {
        [0, 50, 200, 1000, 5000].map(|jitter| Case {
            special,
            jitter: Duration::from_micros(jitter),
            ..CASE
        })
    })
}

/// Whichever requests are slow and however their replies are timed, the client
/// finds out that they are not lost.
#[test]
fn slow_replies_at_regular_intervals_are_noticed() {
    for case in cases() {
        let outcome = simulate(case);
        assert!(outcome.noticed_after.is_some(), "{case:?}: {outcome:?}");
        assert!(outcome.lost < outcome.special / 10, "{case:?}: {outcome:?}");
    }
}

/// The same if all replies are slow now, but some are lost. Then the target is
/// silent at first, and one request at a time finds out.
#[test]
fn slow_replies_are_noticed_although_others_are_lost_at_regular_intervals() {
    for case in cases() {
        let case = Case {
            special_delay: None,
            delay: Duration::from_millis(300),
            ..case
        };
        let outcome = simulate(case);
        assert!(outcome.noticed_after.is_some(), "{case:?}: {outcome:?}");
    }
}

/// During an outage, the sockets are held by lost requests, and most of the
/// others wait until it is too late to send them. Some replies are slow after it.
/// This must be noticed as soon, and all that the sockets allow be sent again.
#[test]
fn slow_replies_are_noticed_after_an_outage() {
    let sec = Duration::from_secs;
    // Requests per second, sockets, and how many requests must be answered.
    let loads = [(1500, 16, 200), (1500, 100, 1400), (20, 4, 19), (5, 2, 4)];
    for (rate, sockets, per_second) in loads {
        for timeout in [Duration::from_millis(800), sec(5)] {
            for outage in [1, 3] {
                let end = sec(2 + outage);
                let case = Case {
                    interval: sec(1) / rate,
                    sockets,
                    timeout,
                    loss_timeout: sec(1),
                    outage: (sec(2), end),
                    changes_at: end,
                    judged_from: end + sec(3),
                    end: end + sec(6),
                    ..CASE
                };
                let outcome = simulate(case);
                let after = outcome.noticed_after;
                assert!(after.is_some_and(|t| t < sec(3)), "{case:?}: {outcome:?}");
                let enough = 3 * per_second;
                assert!(outcome.answered >= enough, "{case:?}: {outcome:?}");
            }
        }
    }
}

/// There are sockets for a part of the requests only, and nothing is known when the
/// first ones have waited. They are sent too late, and so are all after them, as
/// each holds its socket until it times out.
#[test]
fn a_slow_server_without_enough_sockets_loses_nothing_from_the_start() {
    let ms = Duration::from_millis;
    // With 2 sockets, the first ones to wait get about as much time as the replies
    // before them needed, so some just miss theirs.
    for (delay, sockets) in [(125, 2), (150, 10), (175, 3), (200, 20)] {
        for (jitter, seed) in [1, 10]
            .into_iter()
            .flat_map(|j| (0..500).map(move |s| (j, s)))
        {
            let case = Case {
                interval: ms(5),
                sockets,
                timeout: ms(250),
                special_delay: Some(ms(delay)),
                delay: ms(delay),
                jitter: ms(jitter),
                changes_at: ms(0),
                judged_from: ms(0),
                end: ms(1500),
                seed,
                ..CASE
            };
            let outcome = simulate(case);
            assert_eq!(outcome.lost, 0, "{case:?}: {outcome:?}");
            let possible = 1500 / delay * sockets as u64;
            assert!(outcome.answered > possible / 2, "{case:?}: {outcome:?}");
        }
    }
}

/// Loss that never changes is no reason to refuse requests. Only if about 30 % or
/// more get lost, the start of a test can look like an outage, and some requests
/// of the first seconds are refused.
#[test]
fn steady_loss_turns_few_requests_away() {
    const SECONDS: u64 = 20;
    let sec = Duration::from_secs;
    for percent in [1, 10, 20, 30, 45, 60] {
        // With few sockets, few are lost at a time.
        for (rate, sockets) in [(65, 8), (300, 16), (1500, 128), (1500, 600)] {
            let mut turned_away = Vec::new();
            for seed in 0..3 {
                let case = Case {
                    interval: sec(1) / rate,
                    sockets,
                    timeout: sec(5),
                    loss_timeout: sec(1),
                    special: Special::Share(f64::from(percent) / 100.0),
                    special_delay: None,
                    changes_at: sec(0),
                    judged_from: sec(0),
                    end: sec(SECONDS),
                    seed,
                    ..CASE
                };
                turned_away.push(simulate(case).turned_away);
            }
            let sum: u64 = turned_away.iter().sum();
            let sent = u64::from(rate) * SECONDS * turned_away.len() as u64;
            let accepted = match percent {
                ..=20 => 0,
                21..=30 => sent * 2 / 100,
                _ => sent * 8 / 100,
            };
            let case = format!("{percent} %, {rate}/s, {sockets} sockets");
            assert!(sum <= accepted, "{case}: {turned_away:?} of {sent}");
        }
    }
}

/// Many requests wait after an outage. If the server only takes small bursts, it
/// must not get all of them at once: it would lose most, which would hold the
/// sockets like an outage, and so on.
#[test]
fn a_server_near_its_limit_recovers_from_an_outage() {
    let ms = Duration::from_millis;
    let many = [(1235, 600, 65.0), (1235, 128, 20.0)];
    // Then few are lost.
    let few = [
        (1235, 24, 8.0),
        (1235, 16, 20.0),
        (300, 32, 8.0),
        (65, 16, 4.0),
        (65, 8, 4.0),
        (20, 8, 2.0),
    ];
    // If it is silent from the start, it is not known how much it usually loses.
    let outages = [
        (20_000, 500),
        (20_000, 1000),
        (0, 300),
        (0, 1000),
        (0, 2000),
        (0, 3000),
        // The same if only a few were answered before.
        (50, 1000),
        (200, 1000),
    ];
    for (rate, sockets, burst) in many.into_iter().chain(few) {
        for (start, outage) in outages {
            let end = start + outage;
            let case = Case {
                interval: Duration::from_secs(1) / rate,
                sockets,
                timeout: ms(5000),
                loss_timeout: ms(1000),
                special: Special::Share(0.0),
                delay: ms(0),
                capacity: (f64::from(rate) / 0.95, burst),
                outage: (ms(start), ms(end)),
                changes_at: ms(0),
                judged_from: ms(end + 3000),
                end: ms(end + 6000),
                ..CASE
            };
            let outcome = simulate(case);
            let enough = u64::from(rate) * 3 * 95 / 100;
            assert!(outcome.answered >= enough, "{case:?}: {outcome:?}");
        }
    }
}
