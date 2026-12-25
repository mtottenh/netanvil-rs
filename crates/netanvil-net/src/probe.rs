//! What a request has to expect that gets a connection now.
//!
//! This is only about whether a request that waited is too late to be sent. It
//! must not be fooled by a target that stopped for a moment: then the requests on
//! all connections are slow at once, and those that waited meanwhile would be
//! given up, although replies are fast again. With them, the highest latencies of
//! the test would be missing.
//!
//! So replies are not counted, as there are as many slow ones as connections.
//! Instead, one request at a time is timed, a probe: the first that gets a
//! connection after the last probe is over. A pause can only slow down one.
//! Selected like this, probes are as slow as requests usually are. The first to
//! be *answered* would be faster than that.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::reply_times::ReplyTimes;

/// How many probes count. If this is higher, it takes longer to notice that a
/// target became slower. If it is lower, a target that is slow for a part of the
/// requests looks as if it were for all.
const KEPT: usize = 15;

/// How many it takes to know anything.
const NEEDED: usize = 3;

/// Older ones say nothing about now.
const VALID_FOR: Duration = Duration::from_secs(10);

/// The latest probes of a target.
#[derive(Default)]
pub(crate) struct Probes {
    /// How long the replies took, and when they arrived.
    latest: RefCell<VecDeque<(Duration, Instant)>>,
    /// How long they usually took, and until when that is so without another. Every
    /// request asks for it, but few change it.
    usual: Cell<Option<(Duration, Instant)>>,
    /// Whether one is on its way.
    is_running: Cell<bool>,
    /// Whether one ended without a reply since the last that had one.
    has_failed: Cell<bool>,
}

impl Probes {
    /// How much of its `timeout` a request has to have left to be sent: what at
    /// least half of the probes needed, and a little more. Zero if too little is
    /// known.
    pub(crate) fn time_to_reply(&self, timeout: Duration, now: Instant) -> Duration {
        let usual = match self.usual.get() {
            Some((usual, until)) if now < until => usual,
            _ => match self.calculate_usual(now) {
                Some(usual) => usual,
                None => return Duration::ZERO,
            },
        };
        // Never ask for all of the timeout, or nothing would be sent to a target
        // that is that slow.
        usual + (usual / 4).min(timeout.saturating_sub(usual) / 2)
    }

    /// `None` if too little is known.
    fn calculate_usual(&self, now: Instant) -> Option<Duration> {
        // In nanoseconds, which are quicker to sort.
        let mut times = [0; KEPT];
        let mut n = 0;
        let mut first = now;
        for (took, at) in &*self.latest.borrow() {
            if now.saturating_duration_since(*at) < VALID_FOR {
                times[n] = took.as_nanos() as u64;
                n += 1;
                first = first.min(*at);
            }
        }
        if n < NEEDED {
            return None;
        }
        times[..n].sort_unstable();
        let usual = Duration::from_nanos(times[(n - 1) / 2]);
        self.usual.set(Some((usual, first + VALID_FOR)));
        Some(usual)
    }

    /// A request that is no probe was sent at `since` and is answered `now`.
    ///
    /// If a target became much slower, probes that had waited time out, and prove
    /// nothing. Then a request that had more time takes their place, unless it was
    /// on its way together with the last one that counts.
    pub(crate) fn answered_another(&self, since: Instant, now: Instant) {
        let last = self.latest.borrow().back().map(|(_, at)| *at);
        if self.has_failed.get() && last.is_none_or(|at| since >= at) {
            self.add(now - since, now);
        }
    }

    fn add(&self, took: Duration, now: Instant) {
        self.has_failed.set(false);
        let mut latest = self.latest.borrow_mut();
        if latest.len() == KEPT {
            latest.pop_front();
        }
        latest.push_back((took, now));
        self.usual.set(None);
    }
}

/// A request that is timed.
pub(crate) struct Probe {
    replies: Rc<ReplyTimes>,
    since: Instant,
    is_answered: bool,
}

impl Probe {
    /// For a request that is sent at `since`. `None` if there is a probe already.
    pub(crate) fn start(replies: &Rc<ReplyTimes>, since: Instant) -> Option<Self> {
        let is_running = replies.probes.is_running.replace(true);
        (!is_running).then(|| Self {
            replies: replies.clone(),
            since,
            is_answered: false,
        })
    }

    pub(crate) fn answered(mut self, now: Instant) {
        let took = now.saturating_duration_since(self.since);
        self.replies.probes.add(took, now);
        self.is_answered = true;
    }
}

impl Drop for Probe {
    /// If there was no reply, for whatever reason, it proves nothing.
    fn drop(&mut self) {
        if !self.is_answered {
            self.replies.probes.has_failed.set(true);
        }
        self.replies.probes.is_running.set(false);
    }
}

#[cfg(test)]
mod tests {
    use rand::rngs::SmallRng;
    use rand::{Rng, SeedableRng};

    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(1);

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    /// `limit` requests at a time, one after the other on each connection. Each
    /// takes what `took` says for the time at which it is sent, until `end`.
    fn simulate(
        replies: &Rc<ReplyTimes>,
        limit: usize,
        start: Instant,
        end: Duration,
        took: impl Fn(Duration) -> Duration,
    ) {
        let mut running: Vec<(Duration, Duration, Option<Probe>)> = Vec::new();
        let send = |now: Duration| (now + took(now), now, Probe::start(replies, start + now));
        running.extend((0..limit).map(|_| send(ms(0))));
        loop {
            let next = running.iter_mut().min_by_key(|r| r.0).unwrap();
            let (now, sent, probe) = std::mem::replace(next, (ms(0), ms(0), None));
            match probe {
                Some(probe) => probe.answered(start + now),
                None => replies.probes.answered_another(start + sent, start + now),
            }
            if now >= end {
                return;
            }
            *next = send(now);
        }
    }

    #[test]
    fn a_pause_does_not_make_a_target_look_slow() {
        for limit in [1, 10, 100, 1000] {
            let (replies, start) = (Rc::<ReplyTimes>::default(), Instant::now());
            // Every quarter of a second, it stops for 200 ms.
            simulate(&replies, limit, start, ms(3000), |sent| {
                let into = sent.as_millis() as u64 % 250;
                ms(if into < 200 { 200 - into + 1 } else { 1 })
            });
            let needed = replies.probes.time_to_reply(TIMEOUT, start + ms(3000));
            assert!(needed <= ms(2), "{limit}: {needed:?}");
        }
    }

    #[test]
    fn a_target_that_became_slow_is_noticed() {
        for limit in [1, 10, 1000] {
            let (replies, start) = (Rc::<ReplyTimes>::default(), Instant::now());
            simulate(&replies, limit, start, ms(3000), |sent| match sent {
                sent if sent < ms(1000) => ms(5),
                _ => ms(200),
            });
            let needed = replies.probes.time_to_reply(TIMEOUT, start + ms(3000));
            assert_eq!(needed, ms(250));
        }
    }

    /// The other requests can still be answered in time. This is what so many
    /// probes are for: with 5, it would look slow for a tenth of the time.
    #[test]
    fn a_target_that_is_slow_for_some_requests_does_not_look_slow() {
        let mut random = SmallRng::seed_from_u64(0);
        let (replies, start) = (Rc::<ReplyTimes>::default(), Instant::now());
        let mut looked_slow = 0;
        for i in 0..10_000 {
            let now = start + ms(i);
            let took = ms(if random.gen_bool(0.25) { 500 } else { 5 });
            Probe::start(&replies, now - took).unwrap().answered(now);
            looked_slow += u32::from(replies.probes.time_to_reply(TIMEOUT, now) > ms(100));
        }
        assert!(looked_slow < 400, "{looked_slow} of 10000");
    }

    #[test]
    fn in_doubt_there_is_enough_time() {
        let (replies, now) = (Rc::<ReplyTimes>::default(), Instant::now());
        let needed = |now| replies.probes.time_to_reply(TIMEOUT, now);
        for expected in [0, 0, 850] {
            assert_eq!(needed(now), ms(0));
            Probe::start(&replies, now - ms(700)).unwrap().answered(now);
            assert_eq!(needed(now), ms(expected));
        }
        // What was calculated is not used for longer than what it is based on.
        assert_eq!(needed(now + VALID_FOR - ms(1)), ms(850));
        assert_eq!(needed(now + VALID_FOR), ms(0));
    }

    #[test]
    fn what_was_calculated_does_not_outlive_news() {
        let (replies, now) = (Rc::<ReplyTimes>::default(), Instant::now());
        let needed = || replies.probes.time_to_reply(TIMEOUT, now);
        let answered = |took| Probe::start(&replies, now - took).unwrap().answered(now);
        (0..3).for_each(|_| answered(ms(400)));
        assert_eq!(needed(), ms(500));
        (0..4).for_each(|_| answered(ms(4)));
        assert_eq!(needed(), ms(5));
    }

    #[test]
    fn what_was_calculated_is_as_old_as_the_oldest_probe() {
        let (replies, start) = (Rc::<ReplyTimes>::default(), Instant::now());
        let needed = |at| replies.probes.time_to_reply(TIMEOUT, start + at);
        for (at, took) in [(0, 4), (4000, 400), (5000, 4), (6000, 400)] {
            let now = start + ms(at);
            let probe = Probe::start(&replies, now - ms(took)).unwrap();
            probe.answered(now);
        }
        assert_eq!(needed(ms(9000)), ms(5));
        // Two of the other three were slow.
        assert_eq!(needed(ms(10_000)), ms(500));
    }

    #[test]
    fn another_request_replaces_a_probe_without_a_reply() {
        let (replies, now) = (Rc::<ReplyTimes>::default(), Instant::now());
        let kept = || replies.probes.latest.borrow().len();
        let probe = Probe::start(&replies, now).unwrap();
        assert!(Probe::start(&replies, now).is_none());
        replies.probes.answered_another(now, now + ms(10));
        assert_eq!(kept(), 0);
        drop(probe);
        replies.probes.answered_another(now, now + ms(10));
        assert_eq!(kept(), 1);
        // One is enough, and all that were on their way with it are no news.
        replies.probes.answered_another(now + ms(20), now + ms(30));
        drop(Probe::start(&replies, now).unwrap());
        replies.probes.answered_another(now, now + ms(11));
        assert_eq!(kept(), 1);
        replies.probes.answered_another(now + ms(10), now + ms(12));
        assert_eq!(kept(), 2);
        assert_eq!(Rc::strong_count(&replies), 1);
    }
}
