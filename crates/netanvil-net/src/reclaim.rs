//! Giving up on requests that are unlikely to be answered, to make room.
//!
//! A request whose datagram or reply got lost waits until the request timeout.
//! Meanwhile it occupies one of a limited number of sockets, and counts
//! towards the limit on requests in flight. If many do, nothing is left for
//! requests that would be answered. If the server is merely slow, on the
//! other hand, giving up on requests early would leave nothing but failures.
//!
//! The two are told apart by the order of replies. A request that was sent much
//! later and has been answered already is evidence that an earlier one will
//! not be. A server that answers slowly, but in order, never provides it.
//!
//! If there is no room for that later request, there is no evidence either. A
//! single request then has to give up without it, to find out.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Once;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use crate::oneshot::{oneshot, Receiver, Sender};

/// Requests that may give up for each reply that overtook them.
///
/// A single reply can be misleading. After a request to a slow target gave up,
/// its reply is still on its way, and reaches a later request if that got a
/// socket with the same port. If this made all the others give up, there would
/// be thousands of such replies, and it would never end. With this limit, it
/// only goes on if a good part of the later requests is answered.
///
/// Where requests really get lost, this makes enough room as long as at least
/// one in 33 is answered.
const GIVE_UP_PER_REPLY: usize = 32;

/// Requests over UDP that wait for their reply.
pub struct Reclaimer {
    loss_timeout: Duration,
    targets: RefCell<HashMap<SocketAddr, Rc<Waiting>>>,
    /// How many there are.
    in_flight: Cell<usize>,
    /// How many there may be before some have to give up.
    max_in_flight: Cell<usize>,
    /// Requests that were told to give up, but have not done so yet.
    giving_up: Cell<usize>,
}

/// Requests to one target.
#[derive(Default)]
pub struct Waiting {
    /// In the order they were sent. Answered ones may linger.
    queue: RefCell<VecDeque<Entry>>,
    /// When the latest of the answered requests was sent.
    latest_answered: Cell<Option<Instant>>,
    answered_at: Cell<Option<Instant>>,
    /// Moving average of how long replies take.
    usual_wait: Cell<Option<Duration>>,
    longest_wait: Cell<Duration>,
    /// How many requests may give up because of the replies that overtook them.
    may_give_up: Cell<usize>,
    /// When a request last had to give up without evidence.
    probed_at: Cell<Option<Instant>>,
    /// No longer a target of the test.
    retired: Cell<bool>,
}

struct Entry {
    since: Instant,
    /// Tells the request to give up. Abandoned once the reply arrived.
    give_up: Sender<()>,
}

/// Held by a request while it waits. Resolves to the time it has waited when
/// it has to give up.
pub struct GiveUp<'a> {
    owner: &'a Reclaimer,
    waiting: &'a Waiting,
    since: Instant,
    told: Receiver<()>,
}

impl Reclaimer {
    pub fn new(loss_timeout: Duration) -> Self {
        Self {
            loss_timeout,
            targets: RefCell::default(),
            in_flight: Cell::new(0),
            max_in_flight: Cell::new(usize::MAX),
            giving_up: Cell::new(0),
        }
    }

    /// The worker does not send more than `limit` requests at once. Stay below
    /// that: once it is reached, requests are dropped before they get here.
    pub fn set_in_flight_limit(&self, limit: Option<usize>) {
        let max = limit.map_or(usize::MAX, |limit| (limit - limit / 4).max(1));
        self.max_in_flight.set(max);
    }

    /// The requests to `target`.
    pub fn waiting(&self, target: SocketAddr) -> Rc<Waiting> {
        let mut targets = self.targets.borrow_mut();
        targets.entry(target).or_default().clone()
    }

    /// The targets of the test changed to those that `keep` selects. Requests
    /// to others are the first to make room.
    pub fn retain(&self, keep: impl Fn(&SocketAddr) -> bool) {
        self.targets.borrow_mut().retain(|target, waiting| {
            waiting.retired.set(!keep(target));
            !waiting.retired.get() || waiting.oldest().is_some()
        });
    }

    /// A request was sent. Others may have to give up because of it.
    pub fn sent<'a>(&'a self, waiting: &'a Waiting) -> GiveUp<'a> {
        let (give_up, told) = oneshot();
        let since = Instant::now();
        waiting.push(Entry { since, give_up });
        self.in_flight.set(self.in_flight.get() + 1);
        self.reclaim(self.excess());
        GiveUp {
            owner: self,
            waiting,
            since,
            told,
        }
    }

    /// How many requests more than there may be wait for a reply.
    pub(crate) fn excess(&self) -> usize {
        let max = self.max_in_flight.get();
        self.in_flight.get().saturating_sub(max)
    }

    /// Make room for `needed` requests as far as that is justified.
    ///
    /// Called when a request has to wait for a socket or cannot be sent at all,
    /// and whenever a reply arrives while others wait.
    pub fn reclaim(&self, needed: usize) {
        if needed <= self.giving_up.get() {
            return;
        }
        let now = Instant::now();
        let targets = self.targets.borrow();
        while self.giving_up.get() < needed {
            let hopeless = targets
                .values()
                .filter(|w| w.is_oldest_hopeless(self.loss_timeout, now))
                .min_by_key(|w| w.oldest());
            // A target that has gone silent provides no evidence, but it may
            // have come back meanwhile. One request at a time finds out.
            let chosen = hopeless.or_else(|| {
                let silent = |w: &&Rc<Waiting>| w.is_silent(self.loss_timeout, now);
                let silent = targets.values().find(silent)?;
                silent.probed_at.set(Some(now));
                Some(silent)
            });
            let Some(chosen) = chosen else {
                return;
            };
            let may_give_up = &chosen.may_give_up;
            may_give_up.set(may_give_up.get().saturating_sub(1));
            self.take_from(chosen);
        }
    }

    fn take_from(&self, waiting: &Waiting) {
        static WARNED: Once = Once::new();
        WARNED.call_once(|| {
            tracing::warn!(
                "too many UDP requests wait for replies; some without a reply after {:?} \
                 are given up to send others, and count as errors of the client",
                self.loss_timeout
            );
        });
        let entry = waiting.queue.borrow_mut().pop_front();
        if let Some(entry) = entry {
            self.giving_up.set(self.giving_up.get() + 1);
            let _ = entry.give_up.send(());
        }
    }
}

impl Waiting {
    fn push(&self, entry: Entry) {
        let mut queue = self.queue.borrow_mut();
        // Answered requests are only removed from the front. Behind a request
        // whose reply is lost they pile up, so remove them all now and then.
        if queue.len() >= 64 && queue.len() == queue.capacity() {
            queue.retain(|e| !e.give_up.is_abandoned());
            // Grow if that did not help much, or this would be repeated soon.
            if queue.len() > queue.capacity() / 2 {
                let more = queue.capacity();
                queue.reserve(more);
            }
        }
        queue.push_back(entry);
    }

    /// The reply to a request sent at `since` arrived.
    fn answered(&self, since: Instant, margin: Duration) {
        if self.oldest().is_some_and(|oldest| since >= oldest + margin) {
            let more = self.may_give_up.get().saturating_add(GIVE_UP_PER_REPLY);
            self.may_give_up.set(more);
        }
        let now = Instant::now();
        let took = now - since;
        let usual = self.usual_wait.get();
        let usual = usual.map_or(took, |usual| (7 * usual + took) / 8);
        self.usual_wait.set(Some(usual));
        self.longest_wait.set(self.longest_wait.get().max(took));
        self.answered_at.set(Some(now));
        self.latest_answered
            .set(self.latest_answered.get().max(Some(since)));
    }

    /// How long replies take on average, if there were any.
    pub(crate) fn usual_wait(&self) -> Option<Duration> {
        self.usual_wait.get()
    }

    /// The longest that a reply has taken so far.
    pub(crate) fn longest_wait(&self) -> Duration {
        self.longest_wait.get()
    }

    /// When the request that has waited longest was sent.
    fn oldest(&self) -> Option<Instant> {
        let mut queue = self.queue.borrow_mut();
        while queue.front()?.give_up.is_abandoned() {
            queue.pop_front();
        }
        Some(queue.front()?.since)
    }

    /// Whether a request sent `margin` after the oldest was answered already,
    /// and the oldest has waited longer than replies usually take.
    ///
    /// Without the second condition, some would give up when this process was
    /// held up for so long that it finds replies to very different requests at
    /// once, and does not get to see them in order.
    ///
    /// A target that gets no more requests cannot provide that evidence, and
    /// is of no interest any more, so waiting for `margin` is enough there.
    fn is_oldest_hopeless(&self, margin: Duration, now: Instant) -> bool {
        let Some(oldest) = self.oldest() else {
            return false;
        };
        if self.retired.get() && oldest + margin <= now {
            return true;
        }
        let usual = self.usual_wait.get().unwrap_or_default();
        let is_overdue = now.saturating_duration_since(oldest) >= usual + usual / 2;
        let overtaken_by = self.latest_answered.get();
        is_overdue
            && self.may_give_up.get() > 0
            && overtaken_by.is_some_and(|answered| answered >= oldest + margin)
    }

    /// Whether a request has waited for `margin`, and the target answers
    /// nothing any more although it usually would have by now.
    fn is_silent(&self, margin: Duration, now: Instant) -> bool {
        // One that takes seconds, or was never heard of, needs more time.
        // Otherwise there may be a full second of silence each time that the
        // reply to the only request that was sent gets lost.
        let usual = self.usual_wait.get();
        let patience = usual.map_or(margin, |usual| (4 * usual).clamp(margin / 16, margin));
        let since = |at: Instant| now.saturating_duration_since(at);
        self.oldest().is_some_and(|at| since(at) >= margin)
            && self
                .answered_at
                .get()
                .is_none_or(|at| since(at) >= patience)
            && self.probed_at.get().is_none_or(|at| since(at) >= patience)
    }
}

impl GiveUp<'_> {
    /// The reply arrived.
    pub fn answered(self) {
        self.waiting.answered(self.since, self.owner.loss_timeout);
    }
}

impl Future for GiveUp<'_> {
    type Output = Duration;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Duration> {
        let since = self.since;
        Pin::new(&mut self.told).poll(cx).map(|_| since.elapsed())
    }
}

impl Drop for GiveUp<'_> {
    fn drop(&mut self) {
        self.owner.in_flight.set(self.owner.in_flight.get() - 1);
        if !self.told.is_pending() {
            self.owner.giving_up.set(self.owner.giving_up.get() - 1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MARGIN: Duration = Duration::from_millis(20);

    fn setup() -> (Reclaimer, Rc<Waiting>) {
        let reclaimer = Reclaimer::new(MARGIN);
        let waiting = reclaimer.waiting("127.0.0.1:1".parse().unwrap());
        (reclaimer, waiting)
    }

    #[test]
    fn answered_requests_do_not_pile_up_behind_a_lost_one() {
        let (reclaimer, waiting) = setup();
        let _lost = reclaimer.sent(&waiting);
        for _ in 0..100_000 {
            drop(reclaimer.sent(&waiting));
        }
        assert!(waiting.queue.borrow().len() <= 128);
        assert!(waiting.oldest().is_some());
    }

    #[test]
    fn only_requests_overtaken_by_others_are_given_up() {
        let (reclaimer, waiting) = setup();
        let early: Vec<_> = (0..4).map(|_| reclaimer.sent(&waiting)).collect();
        // Overtaken, but by too little.
        reclaimer.sent(&waiting).answered();
        reclaimer.reclaim(4);
        assert!(early.iter().all(|r| r.told.is_pending()));

        std::thread::sleep(MARGIN);
        let late = reclaimer.sent(&waiting);
        // In time, and in order: the server is just slow.
        waiting.answered_at.set(Some(Instant::now()));
        reclaimer.reclaim(4);
        assert!(early.iter().all(|r| r.told.is_pending()));

        late.answered();
        // No more than needed, whoever asks how often.
        for _ in 0..3 {
            reclaimer.reclaim(2);
        }
        let told: Vec<_> = early.iter().map(|r| !r.told.is_pending()).collect();
        assert_eq!(told, [true, true, false, false]);
        drop(early);
        assert_eq!(reclaimer.giving_up.get(), 0);
    }

    #[test]
    fn requests_have_to_be_overdue() {
        let (reclaimer, waiting) = setup();
        let start = Instant::now();
        waiting.usual_wait.set(Some(MARGIN * 100));
        let _in_time = reclaimer.sent(&waiting);
        std::thread::sleep(MARGIN);
        reclaimer.sent(&waiting).answered();
        let usual = waiting.usual_wait().unwrap();
        let hopeless_after = |wait| waiting.is_oldest_hopeless(MARGIN, start + wait);
        assert!(!hopeless_after(usual));
        assert!(hopeless_after(usual * 2));
    }

    #[test]
    fn a_single_reply_makes_only_some_give_up() {
        let (reclaimer, waiting) = setup();
        let early: Vec<_> = (0..100).map(|_| reclaimer.sent(&waiting)).collect();
        // In order, so these say nothing.
        for _ in 0..10 {
            reclaimer.sent(&waiting).answered();
        }
        std::thread::sleep(MARGIN);
        for replies in 1..=3 {
            reclaimer.sent(&waiting).answered();
            reclaimer.reclaim(100);
            let gave_up = told(&early).iter().filter(|told| **told).count();
            assert_eq!(gave_up, replies * GIVE_UP_PER_REPLY);
        }
    }

    fn told(requests: &[GiveUp<'_>]) -> Vec<bool> {
        requests.iter().map(|r| !r.told.is_pending()).collect()
    }

    #[test]
    fn requests_give_up_before_the_in_flight_limit_is_reached() {
        let (reclaimer, waiting) = setup();
        reclaimer.set_in_flight_limit(Some(4)); // so 3 may wait
        let mut early: Vec<_> = (0..2).map(|_| reclaimer.sent(&waiting)).collect();
        std::thread::sleep(MARGIN);
        reclaimer.sent(&waiting).answered();
        // There is evidence, but no need.
        early.push(reclaimer.sent(&waiting));
        assert_eq!(told(&early), [false, false, false]);
        early.push(reclaimer.sent(&waiting));
        assert_eq!(told(&early), [true, false, false, false]);
        // The first has not made room yet, but that is already on its way.
        reclaimer.reclaim(1);
        assert_eq!(told(&early), [true, false, false, false]);
        drop(early.remove(0));
        assert_eq!(
            (reclaimer.in_flight.get(), reclaimer.giving_up.get()),
            (3, 0)
        );
        early.push(reclaimer.sent(&waiting));
        assert_eq!(told(&early), [true, false, false, false]);
    }

    #[test]
    fn requests_to_removed_targets_make_room_first() {
        let (reclaimer, waiting) = setup();
        let (kept, gone) = (
            "127.0.0.1:1".parse().unwrap(),
            "127.0.0.1:2".parse().unwrap(),
        );
        let other = reclaimer.waiting(gone);
        let requests: Vec<_> = [&waiting, &other, &other, &other]
            .map(|w| reclaimer.sent(w))
            .into();
        reclaimer.retain(|target| *target == kept);
        reclaimer.reclaim(2);
        assert_eq!(told(&requests), [false; 4]);
        std::thread::sleep(MARGIN);
        reclaimer.reclaim(2);
        assert_eq!(told(&requests), [false, true, true, false]);

        // Forgotten once nothing waits any more.
        reclaimer.retain(|target| *target == kept);
        assert_eq!(reclaimer.targets.borrow().len(), 2);
        drop(requests);
        reclaimer.retain(|target| *target == kept);
        assert_eq!(reclaimer.targets.borrow().len(), 1);

        // A target can come back.
        let request = reclaimer.sent(&other);
        reclaimer.targets.borrow_mut().insert(gone, other.clone());
        reclaimer.retain(|_| true);
        std::thread::sleep(MARGIN);
        assert!(!other.is_oldest_hopeless(MARGIN, Instant::now()));
        drop(request);
    }

    #[test]
    fn silent_target_is_probed_with_one_socket_at_a_time() {
        let (reclaimer, waiting) = setup();
        let requests: Vec<_> = (0..4).map(|_| reclaimer.sent(&waiting)).collect();
        let told = || requests.iter().filter(|r| !r.told.is_pending()).count();
        reclaimer.reclaim(4);
        assert_eq!(told(), 0);
        for probes in 1..3 {
            std::thread::sleep(MARGIN);
            reclaimer.reclaim(4);
            reclaimer.reclaim(4);
            assert_eq!(told(), probes);
        }
    }

    /// If replies are fast, there is no point in waiting for long to see that a
    /// probe is lost as well.
    #[test]
    fn a_fast_target_is_probed_more_often() {
        let margin = Duration::from_millis(160);
        for (usual, patience) in [(1, 10), (15, 60), (100, 160)] {
            let (usual, patience) = (
                Duration::from_millis(usual),
                Duration::from_millis(patience),
            );
            let waiting = Waiting::default();
            let start = Instant::now();
            waiting.usual_wait.set(Some(usual));
            waiting.answered_at.set(Some(start));
            let (give_up, _told) = oneshot();
            waiting.push(Entry {
                since: start,
                give_up,
            });
            let ms = Duration::from_millis(1);
            assert!(!waiting.is_silent(margin, start + margin - ms));
            let mut now = start + margin;
            for _ in 0..3 {
                assert!(waiting.is_silent(margin, now), "{usual:?}");
                waiting.probed_at.set(Some(now));
                assert!(!waiting.is_silent(margin, now + patience - ms));
                now += patience;
            }
            waiting.answered_at.set(Some(now));
            assert!(!waiting.is_silent(margin, now + patience - ms));
        }
    }

    #[test]
    fn usual_wait_follows_the_replies() {
        let (reclaimer, waiting) = setup();
        assert_eq!(waiting.usual_wait(), None);
        let first = reclaimer.sent(&waiting);
        std::thread::sleep(Duration::from_millis(40));
        first.answered();
        let slow = waiting.usual_wait().unwrap();
        assert!(slow >= Duration::from_millis(40));
        for _ in 0..50 {
            reclaimer.sent(&waiting).answered();
        }
        assert!(waiting.usual_wait().unwrap() < slow / 4);
        assert_eq!(waiting.longest_wait(), slow);
    }
}
