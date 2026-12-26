//! How long a target takes to reply, and what follows from that for requests
//! that had to wait for a connection or socket.
//!
//! Such a request has less than the timeout left. If that is not enough for a
//! reply, sending it is worse than useless: it times out, which says nothing
//! about the target, and occupies its connection until then. When requests
//! arrive faster than the connections can carry them, all have waited, and
//! hardly any would be answered.
//!
//! What is enough is judged by the latest replies. This must not hide that a
//! target became slower, so now and then a request gets nearly all of its time.

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

use rand::rngs::SmallRng;
use rand::{Rng, SeedableRng};

use crate::probe::Probes;

/// How long the next reply may take is judged by the latest ones, in two periods.
/// A period ends after this many replies, or after this time if there are fewer.
/// So what happened at the start does not count for the rest of the test.
const PERIOD_REPLIES: usize = 256;
const PERIOD: Duration = Duration::from_secs(10);

/// For so many requests without a reply, one gets more time, on average. Few
/// enough to notice slow replies soon, but a request that is really lost then
/// holds its socket for the whole timeout.
const UNANSWERED_PER_SAMPLE: f64 = 4.0;

/// Over how many of the next requests that chance is spread. If this were short,
/// it would always be the same ones after a request without a reply.
const SAMPLES_SPREAD: f64 = 64.0;

/// After a slow reply, this many more get more time, to see whether others are
/// that slow. Until then, it is this share of all: with every request, the ones
/// that have waited would never get a socket.
const SAMPLES_AFTER_SLOW_REPLY: u32 = 64;
const SAMPLED_AFTER_SLOW_REPLY: f64 = 0.5;

/// While a target is silent and no request with more time is on its way, each
/// that is sent leads to one with this probability.
const SAMPLED_IN_SILENCE: f64 = 0.25;

/// The replies of one target.
#[derive(Default)]
pub struct ReplyTimes {
    /// When the latest two of the answered requests were sent, and answered.
    latest_answered: Cell<[Option<(Instant, Instant)>; 2]>,
    /// When the first request after the last reply was sent.
    unanswered_since: Cell<Option<Instant>>,
    /// Until when a request that was given more time may be answered.
    tried_until: Cell<Option<Instant>>,
    /// Moving average of how long replies take.
    pub(crate) usual_wait: Cell<Option<Duration>>,
    /// The slowest replies of this period and the one before.
    slowest: RefCell<[Slowest; 2]>,
    /// Requests without a reply that have not led to a sample yet.
    unanswered: Cell<f64>,
    /// How many requests are still to be given more time because of a slow reply.
    samples: Cell<u32>,
    /// What a request for a connection has to expect.
    pub(crate) probes: Probes,
    dice: Dice,
}

/// What is of interest about the replies of a period.
#[derive(Default)]
struct Slowest {
    since: Option<Instant>,
    replies: usize,
    longest: Duration,
    /// When that reply arrived.
    longest_at: Option<Instant>,
    /// Only of requests that were sent after that. If the target stops for a
    /// moment, as many replies are slow as there are requests on their way. That
    /// is still one accident.
    second_longest: Duration,
}

/// Selects requests at random.
struct Dice(RefCell<SmallRng>);

impl Default for Dice {
    /// Different for each target and core, but in unit tests always the same.
    fn default() -> Self {
        Self(RefCell::new(match cfg!(test) {
            true => SmallRng::seed_from_u64(0),
            false => SmallRng::from_entropy(),
        }))
    }
}

impl Dice {
    fn hits(&self, probability: f64) -> bool {
        self.0.borrow_mut().gen_bool(probability)
    }
}

impl ReplyTimes {
    #[cfg(test)]
    pub(crate) fn with_seed(seed: u64) -> Self {
        Self {
            dice: Dice(RefCell::new(SmallRng::seed_from_u64(seed))),
            ..Self::default()
        }
    }

    /// A request was sent.
    pub(crate) fn sent(&self, now: Instant) {
        if self.unanswered_since.get().is_none() {
            self.unanswered_since.set(Some(now));
        }
    }

    /// The reply to a request sent at `since` arrived `now`.
    pub(crate) fn answered(&self, since: Instant, now: Instant) {
        let is_slow = |longest| now - since > longest + longest / 4;
        if self.longest_wait().is_some_and(is_slow) {
            self.samples.set(SAMPLES_AFTER_SLOW_REPLY);
        }
        self.reply_took(now - since, now);
        self.answered_one_sent_at(since, now);
    }

    /// A request ended without a reply, but was not told to give up.
    pub(crate) fn not_answered(&self) {
        // There can be any number before the first one has to queue.
        let unanswered = self.unanswered.get() + 1.0;
        self.unanswered.set(unanswered.min(SAMPLES_SPREAD));
    }

    pub(crate) fn answered_one_sent_at(&self, since: Instant, now: Instant) {
        let [latest, second] = self.latest_answered.get();
        let this = Some((since, now));
        self.latest_answered.set(match this > latest {
            true => [this, latest],
            false => [latest, second.max(this)],
        });
        self.unanswered_since.set(None);
        self.tried_until.set(None);
    }

    /// The target needed this long for the reply that arrived `now`.
    pub(crate) fn reply_took(&self, took: Duration, now: Instant) {
        let usual = self.usual_wait.get();
        let usual = usual.map_or(took, |usual| (7 * usual + took) / 8);
        self.usual_wait.set(Some(usual));
        let mut slowest = self.slowest.borrow_mut();
        let [current, previous] = &mut *slowest;
        let is_over = |since| now.saturating_duration_since(since) >= PERIOD;
        if current.replies == PERIOD_REPLIES || current.since.is_some_and(is_over) {
            *previous = std::mem::take(current);
        }
        current.since.get_or_insert(now);
        current.replies += 1;
        let was_waiting = |at| now.checked_sub(took).is_some_and(|since| since < at);
        let same = [&mut *current, previous]
            .into_iter()
            .find(|period| period.longest_at.is_some_and(was_waiting));
        if let Some(accident) = same {
            if took > accident.longest {
                accident.longest = took;
                accident.longest_at = Some(now);
            }
        } else if took > current.longest {
            current.second_longest = std::mem::replace(&mut current.longest, took);
            current.longest_at = Some(now);
        } else {
            current.second_longest = current.second_longest.max(took);
        }
    }

    /// The longest that a reply to the target should take, judging by the
    /// latest ones. `None` if too little is known.
    ///
    /// The slowest of them is left out, with those that were on their way at the
    /// same time. If they took much longer than all others, it was probably an
    /// accident, and says nothing about the next. Otherwise, requests that had to
    /// wait meanwhile would not be sent any more. They would have had the highest
    /// latency, so the target would look fast because it had stopped.
    pub(crate) fn longest_wait(&self) -> Option<Duration> {
        let [a, b] = &*self.slowest.borrow();
        let mut slowest = [a.longest, a.second_longest, b.longest, b.second_longest];
        slowest.sort_unstable();
        Some(slowest[2]).filter(|longest| !longest.is_zero())
    }

    /// How much of its `timeout` a request has to have left to be sent. Zero if
    /// too little is known.
    pub(crate) fn time_to_reply(&self, timeout: Duration) -> Duration {
        let longest = self.longest_wait();
        longest.map_or(Duration::ZERO, |longest| with_margin(longest, timeout))
    }

    /// How long the slowest of the latest replies took, even if it was the only
    /// one. As long as that is possible, a reply is not certain to be lost. Zero
    /// before the first.
    pub(crate) fn slowest_reply(&self) -> Duration {
        let [a, b] = &*self.slowest.borrow();
        a.longest.max(b.longest)
    }

    /// Whether the target has answered nothing for so long that nobody else can be
    /// to blame for a request without a reply, however little time that had.
    ///
    /// Others had all of their `timeout` meanwhile. When the first of them times
    /// out, a target that is just slow has been silent for that long too. So this
    /// takes longer, and does not depend on which of both is noticed first.
    ///
    /// If requests had to wait, they may not have had enough time for a slow
    /// target. Then one with [more time](Self::selects_sample) must have failed.
    pub(crate) fn is_dead(&self, timeout: Duration, now: Instant) -> bool {
        let margin = (timeout / 2).max(2 * self.slowest_reply());
        self.silence(now) >= timeout.saturating_add(margin)
    }

    /// How long the target has answered nothing although it was sent requests.
    pub(crate) fn silence(&self, now: Instant) -> Duration {
        let since = self.unanswered_since.get().unwrap_or(now);
        now.saturating_duration_since(since)
    }

    /// Decides whether the next request to be sent is the newest of those that
    /// wait for a socket. It has nearly all of its `timeout` left for the reply.
    /// Asked whenever one is sent that had to wait.
    ///
    /// If a target suddenly becomes much slower, requests that had to wait time
    /// out before it replies. If all do, nothing would show that they need more
    /// time. So while a target is silent, one request at a time finds out.
    ///
    /// If it becomes slower for some requests only, it is not silent, but these
    /// get no reply in time either. So some requests find out whenever others get
    /// no reply. This costs nothing while all are answered.
    ///
    /// They are selected at random. A target can be slow at regular intervals, for
    /// example one of five servers behind the same address. If requests were also
    /// selected at intervals, all of them might get to the other four. For the
    /// same reason this is not decided when a request gets no reply, which is
    /// always as long after a slow one, nor when one starts to wait: replies
    /// arrive in bursts, and it would always be the first to be sent after one.
    pub(crate) fn selects_sample(&self, timeout: Duration, now: Instant) -> bool {
        let samples = self.samples.get();
        if samples > 0 && self.dice.hits(SAMPLED_AFTER_SLOW_REPLY) {
            self.samples.set(samples - 1);
            return true;
        }
        if self.has_fallen_silent(now) {
            let is_tried = self.tried_until.get().is_some_and(|end| now < end);
            let is_sample = !is_tried && self.dice.hits(SAMPLED_IN_SILENCE);
            if is_sample {
                self.tried_until.set(now.checked_add(timeout));
            }
            return is_sample;
        }
        let part = self.unanswered.get() / SAMPLES_SPREAD;
        self.unanswered.set(self.unanswered.get() - part);
        self.dice.hits(part / UNANSWERED_PER_SAMPLE)
    }

    /// The same when a request starts to wait: whether it is the first to try since
    /// the target fell silent. There may be only one socket, so do not leave that
    /// to chance. If it finds out nothing, later ones are selected at random.
    pub(crate) fn is_first_try(&self, timeout: Duration, now: Instant) -> bool {
        let is_first = self.tried_until.get().is_none() && self.has_fallen_silent(now);
        if is_first {
            self.tried_until.set(now.checked_add(timeout));
        }
        is_first
    }

    /// Whether replies fail to come although the target was so fast before.
    ///
    /// If nothing but one accident is known, that has to do. The first replies can
    /// be slow, and all requests after them be sent too late.
    fn has_fallen_silent(&self, now: Instant) -> bool {
        let longest = self.longest_wait().unwrap_or(self.slowest_reply());
        !longest.is_zero() && self.silence(now) >= 2 * longest
    }

    /// Whether a request that was sent at `sent` and got no reply until `now`
    /// must be lost, although it did not have all of its `timeout` for that.
    ///
    /// It has to have waited as long as others. If that is less than half of the
    /// timeout, the target may also just have paused, or become slower. Then it
    /// must have answered later requests when this one was overdue, or be silent
    /// for so long that one with [more time](Self::selects_sample) would have
    /// been answered.
    ///
    /// Unless it `had_enough_time` by what was known when it was sent, it may have
    /// got just too little. Then it only takes the little more that others are
    /// given to be certain.
    ///
    /// A single answer is not enough. It can be the reply to a request that gave
    /// up, if a later one got a socket with the same port.
    pub(crate) fn has_lost(
        &self,
        sent: Instant,
        had_enough_time: bool,
        timeout: Duration,
        now: Instant,
    ) -> bool {
        let longest = self.slowest_reply();
        let waited = now.saturating_duration_since(sent);
        if waited < longest {
            return false;
        }
        let is_enough = had_enough_time || waited >= with_margin(longest, timeout);
        if is_enough && waited >= timeout / 2 {
            return true;
        }
        let [_, second] = self.latest_answered.get();
        let is_overtaken = second.is_some_and(|(later, at)| later > sent && at >= sent + longest);
        is_overtaken || self.silence(now) >= timeout.saturating_add(2 * longest)
    }
}

/// How much time is enough for a reply if others took this long. Some may take a
/// little longer. But never ask for all of the timeout, or nothing would be sent to
/// a target that is that slow.
pub(crate) fn with_margin(longest: Duration, timeout: Duration) -> Duration {
    let longest = longest.min(timeout);
    longest + (longest / 4).min((timeout - longest) / 2)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::ops::Range;

    use super::*;

    const MARGIN: Duration = Duration::from_millis(20);

    #[test]
    fn a_margin_is_never_more_than_the_timeout() {
        let ms = Duration::from_millis;
        for (longest, enough) in [(0, 0), (40, 50), (90, 95), (100, 100), (103, 100)] {
            assert_eq!(with_margin(ms(longest), ms(100)), ms(enough), "{longest}");
        }
    }

    #[test]
    fn longest_wait_ignores_an_outlier() {
        let ms = Duration::from_millis;
        let replies = ReplyTimes::default();
        let mut now = Instant::now();
        for (took, longest) in [
            // The only one there is.
            (500, 0),
            (2, 2),
            (3, 3),
            // Not an accident any more.
            (400, 400),
            (450, 450),
            (600, 500),
            (1, 500),
        ] {
            now += ms(took);
            replies.reply_took(ms(took), now);
            let known = replies.longest_wait().unwrap_or_default();
            assert_eq!(known, ms(longest));
        }
    }

    /// It answers what has piled up one after the other, so later requests need
    /// longer and longer. Some were sent when the first ones were answered already.
    #[test]
    fn a_pause_is_one_accident_until_its_last_slow_reply() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let replies = ReplyTimes::default();
        let answered = |sent, now| replies.reply_took(at(now) - at(sent), at(now));
        for sent in [0, 10, 20] {
            answered(sent, sent + 5);
        }
        for (sent, now) in [(100, 400), (110, 450), (420, 780), (770, 1200)] {
            answered(sent, now);
            assert_eq!(replies.longest_wait(), Some(Duration::from_millis(5)));
        }
        // This was sent when the pause was over. So it is the usual time.
        answered(1210, 1510);
        assert!(replies.longest_wait().unwrap() >= Duration::from_millis(300));
    }

    /// A target that has replied to a request sent at the start, after 100 ms, and to
    /// one before.
    /// Another was sent 10 ms after the reply.
    fn answered_once() -> (ReplyTimes, impl Fn(u64) -> Instant) {
        let start = Instant::now();
        let at = move |ms| start + Duration::from_millis(ms);
        let replies = ReplyTimes::default();
        for at in [start, at(100)] {
            replies.reply_took(Duration::from_millis(100), at);
        }
        replies.answered_one_sent_at(start, at(100));
        replies.sent(at(110));
        (replies, at)
    }

    #[test]
    fn a_request_with_little_time_is_only_lost_if_the_target_was_working() {
        let timeout = Duration::from_secs(1);
        let (replies, at) = answered_once();
        let has_lost = |sent, now| replies.has_lost(at(sent), true, timeout, at(now));
        // It may have become slower. Later, that is no explanation any more.
        assert!(!has_lost(900, 1309));
        assert!(has_lost(900, 1310));
        // This was sent too late to say anything.
        assert!(!has_lost(1211, 1310));
        // It has answered a request that was sent at 510 ms, or this was not the
        // reply to that one.
        replies.answered_one_sent_at(at(510), at(590));
        assert!(!has_lost(490, 900));
        // It may have been held up afterwards. Earlier requests should have been
        // answered by then.
        replies.answered_one_sent_at(at(500), at(590));
        assert!(!has_lost(491, 900));
        assert!(has_lost(490, 900));
        // It still works after 499 ms + 100 ms.
        replies.answered_one_sent_at(at(500), at(600));
        assert!(has_lost(499, 600));
        assert!(!has_lost(501, 900));
        assert!(!has_lost(499, 598));
    }

    #[test]
    fn a_request_that_had_most_of_its_time_is_lost_unless_others_needed_more() {
        let timeout = Duration::from_secs(1);
        let (replies, at) = answered_once();
        assert!(!replies.has_lost(at(110), true, timeout, at(609)));
        assert!(replies.has_lost(at(110), true, timeout, at(610)));
        for _ in 0..2 {
            replies.reply_took(Duration::from_millis(700), at(110));
        }
        assert!(!replies.has_lost(at(110), true, timeout, at(809)));
        assert!(replies.has_lost(at(110), true, timeout, at(810)));
    }

    /// It was sent before anything was known, and got just too little time.
    #[test]
    fn a_request_sent_without_knowing_needs_more_than_the_slowest_reply() {
        let timeout = Duration::from_millis(250);
        let (replies, at) = (ReplyTimes::default(), Instant::now());
        let ms = Duration::from_millis;
        replies.reply_took(ms(150), at);
        for (had_enough_time, waited, is_lost) in [
            (true, 149, false),
            (true, 150, true),
            (false, 187, false),
            (false, 188, true),
        ] {
            assert_eq!(
                replies.has_lost(at, had_enough_time, timeout, at + ms(waited)),
                is_lost,
                "{had_enough_time} {waited}"
            );
        }
    }

    /// The first replies can be slow, so that all requests after them are sent too
    /// late. One must get more time before the silence is blamed on the target.
    #[test]
    fn one_reply_is_enough_to_notice_silence() {
        let (replies, start) = (ReplyTimes::default(), Instant::now());
        let ms = Duration::from_millis;
        replies.answered(start, start + ms(150));
        replies.sent(start + ms(160));
        assert_eq!(replies.longest_wait(), None);
        assert!(!replies.is_first_try(ms(250), start + ms(459)));
        assert!(replies.is_first_try(ms(250), start + ms(460)));
    }

    #[test]
    fn nothing_is_known_about_a_target_that_never_answered() {
        let timeout = Duration::from_secs(1);
        let (_, at) = answered_once();
        let replies = ReplyTimes::default();
        replies.sent(at(0));
        assert!(!replies.has_lost(at(0), true, timeout, at(499)));
        assert!(replies.has_lost(at(0), true, timeout, at(500)));
        assert!(!replies.has_lost(at(900), true, timeout, at(999)));
        assert!(replies.has_lost(at(900), true, timeout, at(1000)));
        assert!((0..100).all(|_| !replies.selects_sample(timeout, at(1000))));
    }

    #[test]
    fn a_silent_target_gets_a_request_with_more_time_now_and_then() {
        let timeout = Duration::from_secs(1);
        let (replies, at) = answered_once();
        // They are selected at random, but one of so many certainly is.
        let gets_more_time = |now| (0..100).any(|_| replies.selects_sample(timeout, at(now)));
        assert!(!gets_more_time(309));
        assert!(gets_more_time(310));
        // One at a time.
        assert!(!gets_more_time(311));
        assert!(!gets_more_time(1309));
        // The first one is certain, all others are left to chance.
        assert!(!replies.is_first_try(timeout, at(1310)));
        assert!(gets_more_time(1310));
        // It has answered, so there is no question any more.
        replies.answered_one_sent_at(at(1310), at(1400));
        assert!(!gets_more_time(9000));
        // If it falls silent again, the next one does not wait for the end of
        // the last attempt.
        replies.sent(at(1410));
        assert!(!gets_more_time(1609));
        assert!(!replies.is_first_try(timeout, at(1609)));
        assert!(replies.is_first_try(timeout, at(1610)));
        assert!(!gets_more_time(1610));
        // Not the same one each time.
        let selected = (0..100).map(|i| {
            let now = at(2610 + 1000 * i);
            (0..100).position(|_| replies.selects_sample(timeout, now))
        });
        let selected: HashSet<_> = selected.collect();
        assert!(selected.len() > 5, "{selected:?}");
    }

    #[test]
    fn some_requests_get_more_time_if_others_get_no_reply() {
        let replies = ReplyTimes::default();
        let start = Instant::now();
        // One request per ms that had to wait. Returns which of them led to one
        // with more time.
        let selected = |requests: Range<u32>, is_lost: fn(u32) -> bool| {
            let is_selected = |i: &u32| {
                let sent = start + Duration::from_millis(1) * *i;
                let now = sent + MARGIN;
                replies.sent(sent);
                match is_lost(*i) {
                    true => replies.not_answered(),
                    false => replies.answered(sent, now),
                }
                replies.selects_sample(MARGIN * 10, now)
            };
            requests.filter(is_selected).collect::<Vec<_>>()
        };
        assert!(selected(0..1000, |_| false).is_empty());
        // One for four that got no reply.
        let some = selected(1000..21_000, |i| i % 5 == 0);
        assert!((900..1100).contains(&some.len()), "{}", some.len());
        // At any time, wherever the last one without a reply was.
        for rest in 0..5 {
            let n = some.iter().filter(|i| **i % 5 == rest).count();
            assert!((150..250).contains(&n), "{rest}: {n}");
        }
        // And no more some time after all are answered again.
        selected(21_000..22_000, |_| false);
        assert!(selected(22_000..30_000, |_| false).is_empty());
    }

    #[test]
    fn more_requests_get_more_time_after_a_slow_reply() {
        let replies = ReplyTimes::default();
        let sent = Instant::now();
        for at in [sent - MARGIN, sent] {
            replies.reply_took(MARGIN, at);
        }
        let now = sent + MARGIN * 5 / 4 + Duration::from_nanos(1);
        replies.sent(sent);
        replies.answered(sent, now);
        let is_sample = || replies.selects_sample(MARGIN * 10, now);
        let first: Vec<_> = (0..64).map(|_| is_sample()).collect();
        // Half of them, but not every other one.
        assert!(first.windows(2).any(|w| w == [true, true]), "{first:?}");
        let first = first.iter().filter(|is_sample| **is_sample).count();
        assert!((20..45).contains(&first), "{first}");
        let all = first + (0..1000).filter(|_| is_sample()).count();
        assert_eq!(all, SAMPLES_AFTER_SLOW_REPLY as usize);
    }

    #[test]
    fn no_request_is_certainly_lost_before_the_slowest_reply_would_have_come() {
        let timeout = Duration::from_secs(1);
        let (replies, at) = answered_once();
        replies.reply_took(Duration::from_millis(800), at(100));
        assert_eq!(replies.longest_wait(), Some(Duration::from_millis(100)));
        assert!(!replies.has_lost(at(110), true, timeout, at(909)));
        assert!(replies.has_lost(at(110), true, timeout, at(910)));
    }

    /// All that are on their way when the target stops for a moment are slow.
    #[test]
    fn a_pause_is_one_accident() {
        let ms = Duration::from_millis;
        // It also is if a period ends meanwhile.
        for before in [2, PERIOD_REPLIES - 5] {
            let replies = ReplyTimes::default();
            let mut now = Instant::now();
            let mut answered = |sent_before: u64, after: u64| {
                now += ms(after);
                replies.answered(now - ms(sent_before), now);
                replies.longest_wait()
            };
            for _ in 0..before {
                answered(2, 2);
            }
            for i in 0..100 {
                assert_eq!(answered(500 + i % 7, 0), Some(ms(2)));
            }
            assert_eq!(answered(2, 2), Some(ms(2)));
            // Another one, or it became slower.
            assert_eq!(answered(400, 400), Some(ms(400)));
        }
        // That says nothing about others if it is all that is known.
        let (replies, now) = (ReplyTimes::default(), Instant::now());
        for i in 0..10 {
            replies.answered(now - ms(500 + i), now);
            assert_eq!(replies.longest_wait(), None);
        }
    }

    #[test]
    fn longest_wait_forgets_the_past() {
        let ms = Duration::from_millis;
        // Many replies in no time, and few in a long time.
        for (count, pause) in [(PERIOD_REPLIES, ms(0)), (10, PERIOD / 10)] {
            let replies = ReplyTimes::default();
            let mut now = Instant::now();
            let mut period = |took: [u64; 2]| {
                for i in 0..count {
                    let took = ms(*took.get(i).unwrap_or(&1));
                    now += took;
                    replies.reply_took(took, now);
                    now += pause;
                }
                replies.longest_wait().unwrap()
            };
            assert_eq!(period([400, 300]), ms(300));
            // The longest of both.
            assert_eq!(period([350, 1]), ms(350));
            assert_eq!(period([20, 30]), ms(30));
            assert_eq!(period([1, 1]), ms(20));
            assert_eq!(period([1, 1]), ms(1));
        }
    }
}
