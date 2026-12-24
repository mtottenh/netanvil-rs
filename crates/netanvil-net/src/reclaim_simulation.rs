//! The decisions of [`Waiting`] in a client with too few sockets, with a virtual
//! clock. So thousands of seconds of all kinds of timing take no time.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};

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
                Event::LooksAgain(id) if self.is_queued(id) => self.reclaim(now),
                Event::LooksAgain(_) => {}
                Event::WaitedTooLong(id) => self.queue.retain(|(other, _)| *other != id),
            }
            self.serve(now);
        }
    }

    fn is_queued(&self, id: u64) -> bool {
        self.queue.iter().any(|(other, _)| *other == id)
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
        self.newest_next |= self.waiting.is_first_try(timeout, now);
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
            give_up,
        };
        self.in_flight.insert(id, sent);
        let index = self.sent_so_far;
        self.sent_so_far += 1;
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
        let longest = self.waiting.longest_wait();
        if longest >= slowest && self.outcome.noticed_after.is_none() {
            let after = (now - self.start).saturating_sub(self.case.changes_at);
            self.outcome.noticed_after = Some(after);
        }
        self.serve(now);
        self.reclaim(now);
    }

    fn timed_out(&mut self, id: u64, now: Instant) {
        let Some(sent) = self.in_flight.remove(&id) else {
            return self.queue.retain(|(other, _)| *other != id);
        };
        debug_assert_eq!(now, sent.due + self.case.timeout);
        let has_lost = || self.waiting.has_lost(sent.at, self.case.timeout, now);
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
            let has_time = now - due + self.waiting.time_to_reply(timeout) <= timeout;
            if has_time && !self.waiting.turns_away(due) {
                self.newest_next = self.waiting.selects_sample(timeout, now);
                self.send(id, due, true, now);
            }
        }
    }
}

fn simulate(case: Case) -> Outcome {
    let reclaimer = Reclaimer::new(case.loss_timeout);
    let waiting = Rc::new(Waiting {
        dice: Dice(RefCell::new(SmallRng::seed_from_u64(!case.seed))),
        ..Waiting::default()
    });
    let target = SocketAddr::from(([127, 0, 0, 1], 9));
    reclaimer
        .targets
        .borrow_mut()
        .insert(target, waiting.clone());
    let mut simulation = Simulation {
        case,
        start: Instant::now(),
        reclaimer: &reclaimer,
        waiting: &waiting,
        rng: SmallRng::seed_from_u64(case.seed),
        events: BinaryHeap::new(),
        events_so_far: 0,
        due_so_far: 0,
        sent_so_far: 0,
        in_flight: BTreeMap::new(),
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
        [0, 50, 200, 1000, 5000]
            .into_iter()
            .flat_map(move |jitter| {
                (0..3).map(move |seed| Case {
                    special,
                    jitter: Duration::from_micros(jitter),
                    seed,
                    ..CASE
                })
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
            for outage in [1, 3, 10] {
                for seed in 0..3 {
                    let end = sec(2 + outage);
                    let case = Case {
                        interval: sec(1) / rate,
                        sockets,
                        timeout,
                        loss_timeout: sec(1),
                        outage: (sec(2), end),
                        changes_at: end,
                        judged_from: end + sec(3),
                        end: end + sec(8),
                        seed,
                        ..CASE
                    };
                    let outcome = simulate(case);
                    let after = outcome.noticed_after;
                    assert!(after.is_some_and(|t| t < sec(3)), "{case:?}: {outcome:?}");
                    let enough = 5 * per_second;
                    assert!(outcome.answered >= enough, "{case:?}: {outcome:?}");
                }
            }
        }
    }
}
