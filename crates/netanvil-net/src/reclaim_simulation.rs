//! The decisions of [`Waiting`] in a client with too few sockets, with a virtual
//! clock. So thousands of seconds of all kinds of timing take no time.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use super::*;
use crate::oneshot::oneshot;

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
    lost: u64,
    /// How long after the change the client knew how long replies can take.
    noticed_after: Option<Duration>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord, Clone, Copy)]
enum Event {
    Due,
    /// A request ends: when it was due and sent, whether it had to queue, and
    /// whether it was answered.
    End(Instant, Instant, bool, bool),
}

struct Simulation {
    case: Case,
    start: Instant,
    waiting: Waiting,
    rng: SmallRng,
    events: BinaryHeap<Reverse<(Instant, u64, Event)>>,
    events_so_far: u64,
    free: usize,
    sent: u64,
    /// When the requests that wait for a socket were due.
    queue: VecDeque<Instant>,
    newest_next: bool,
    outcome: Outcome,
}

impl Simulation {
    fn at(&mut self, at: Instant, event: Event) {
        self.events_so_far += 1;
        self.events.push(Reverse((at, self.events_so_far, event)));
    }

    fn is_judged(&self, now: Instant) -> bool {
        now >= self.start + self.case.judged_from
    }

    fn send(&mut self, due: Instant, had_to_queue: bool, now: Instant) {
        self.free -= 1;
        self.waiting.push(Entry {
            since: now,
            give_up: oneshot().0,
        });
        let index = self.sent;
        self.sent += 1;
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
        let deadline = due + self.case.timeout;
        let answered_at = delay.map(|delay| now + delay + jitter);
        match answered_at.filter(|at| *at < deadline) {
            Some(at) => self.at(at, Event::End(due, now, had_to_queue, true)),
            None => self.at(deadline, Event::End(due, now, had_to_queue, false)),
        }
    }

    fn due(&mut self, now: Instant) {
        if self.free > 0 {
            return self.send(now, false, now);
        }
        self.queue.push_back(now);
        self.newest_next |= self.waiting.is_first_try(self.case.timeout, now);
    }

    fn ended(&mut self, due: Instant, sent: Instant, queued: bool, answered: bool, now: Instant) {
        let timeout = self.case.timeout;
        if answered {
            self.waiting.answered(sent, Duration::from_secs(10), now);
        } else {
            debug_assert_eq!(now, due + timeout);
            let is_lost = !queued || self.waiting.has_lost(sent, timeout, now);
            self.outcome.lost += u64::from(is_lost && self.is_judged(now));
            self.waiting.not_answered();
        }
        let slowest = self.case.special_delay.max(Some(self.case.delay));
        let has_noticed = slowest.is_some_and(|delay| {
            let longest = self.waiting.longest_wait();
            longest.is_some_and(|longest| longest >= delay)
        });
        if has_noticed && self.outcome.noticed_after.is_none() {
            self.outcome.noticed_after =
                Some((now - self.start).saturating_sub(self.case.changes_at));
        }
        self.free += 1;
        while self.free > 0 {
            let is_newest = std::mem::take(&mut self.newest_next);
            let next = match is_newest {
                true => self.queue.pop_back(),
                false => self.queue.pop_front(),
            };
            let Some(due) = next else {
                return;
            };
            if now - due + self.waiting.time_to_reply(timeout) <= timeout {
                self.newest_next = self.waiting.selects_sample(timeout, now);
                self.send(due, true, now);
            }
        }
    }
}

fn simulate(case: Case) -> Outcome {
    let start = Instant::now();
    let mut simulation = Simulation {
        case,
        start,
        waiting: Waiting {
            dice: Dice(RefCell::new(SmallRng::seed_from_u64(!case.seed))),
            ..Waiting::default()
        },
        rng: SmallRng::seed_from_u64(case.seed),
        events: BinaryHeap::new(),
        events_so_far: 0,
        free: case.sockets,
        sent: 0,
        queue: VecDeque::new(),
        newest_next: false,
        outcome: Outcome::default(),
    };
    simulation.at(start, Event::Due);
    while let Some(Reverse((now, _, event))) = simulation.events.pop() {
        match event {
            Event::Due => {
                if now + case.interval < start + case.end {
                    simulation.at(now + case.interval, Event::Due);
                }
                simulation.due(now);
            }
            Event::End(due, sent, queued, answered) => {
                simulation.ended(due, sent, queued, answered, now)
            }
        }
    }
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
