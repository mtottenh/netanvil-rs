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

/// Replies per target that are remembered for this. They are used up quickly,
/// but if this thread was busy with something else, many arrive at once.
const MAX_EVIDENCE: usize = 8;

/// Requests over UDP that wait for their reply.
pub struct Reclaimer {
    loss_timeout: Duration,
    targets: RefCell<HashMap<SocketAddr, Rc<Waiting>>>,
    /// Targets to which a request can probably give up.
    candidates: RefCell<VecDeque<Rc<Waiting>>>,
    /// When to look through all targets for candidates again.
    next_search: Cell<Option<Instant>>,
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
    /// The latest replies that overtook others.
    evidence: RefCell<VecDeque<Evidence>>,
    answered_at: Cell<Option<Instant>>,
    /// Moving average of how long replies take.
    usual_wait: Cell<Option<Duration>>,
    longest_wait: Cell<Duration>,
    /// When a request last had to give up without evidence.
    probed_at: Cell<Option<Instant>>,
    /// No longer a target of the test.
    retired: Cell<bool>,
    /// Whether this is one of the candidates.
    is_candidate: Cell<bool>,
}

/// A reply to a request that was sent much later than others that still wait.
struct Evidence {
    /// When that request was sent.
    since: Instant,
    /// How many of the others may still give up because of it.
    may_give_up: usize,
}

/// Why a request can give up. The best reason comes first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Reason {
    Retired,
    Overtaken,
    Silent,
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
    waiting: &'a Rc<Waiting>,
    since: Instant,
    told: Receiver<()>,
}

impl Reclaimer {
    pub fn new(loss_timeout: Duration) -> Self {
        Self {
            loss_timeout,
            targets: RefCell::default(),
            candidates: RefCell::default(),
            next_search: Cell::new(None),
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
    /// to others need no further reason to make room.
    pub fn retain(&self, keep: impl Fn(&SocketAddr) -> bool) {
        self.targets.borrow_mut().retain(|target, waiting| {
            waiting.retired.set(!keep(target));
            !waiting.retired.get() || waiting.oldest().is_some()
        });
        // Look for the best candidates anew.
        for target in self.candidates.borrow_mut().drain(..) {
            target.is_candidate.set(false);
        }
        self.next_search.set(None);
    }

    /// A request was sent. Others may have to give up because of it.
    pub fn sent<'a>(&'a self, waiting: &'a Rc<Waiting>) -> GiveUp<'a> {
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
        self.use_candidates(needed, now);
        let may_search = self.next_search.get().is_none_or(|at| at <= now);
        if self.giving_up.get() < needed && may_search {
            self.find_candidates(now);
            self.use_candidates(needed, now);
        }
    }

    /// Let requests to the candidates give up until `needed` do.
    fn use_candidates(&self, needed: usize, now: Instant) {
        while self.giving_up.get() < needed {
            let Some(target) = self.candidates.borrow_mut().pop_front() else {
                return;
            };
            target.is_candidate.set(false);
            match target.reason_to_give_up(self.loss_timeout, now) {
                // It has been answered meanwhile, or something else changed.
                None => continue,
                Some(Reason::Silent) => target.probed_at.set(Some(now)),
                Some(Reason::Overtaken) => {
                    target.use_evidence();
                    self.add_candidate(&target);
                }
                Some(Reason::Retired) => self.add_candidate(&target),
            }
            self.take_from(&target);
        }
    }

    /// Look at all targets, as time alone can turn them into candidates. The
    /// other way to become one is a reply, and [`GiveUp::answered`] notices it.
    ///
    /// If there are hundreds of targets, this takes too long to do it for each
    /// request that cannot be sent. The pause grows with their number, so it is
    /// always a small part of the time.
    fn find_candidates(&self, now: Instant) {
        let targets = self.targets.borrow();
        let pause = Duration::from_micros(10) * targets.len() as u32;
        self.next_search
            .set(Some(now + pause.min(self.loss_timeout / 16)));
        let mut found: Vec<_> = targets
            .values()
            .filter_map(|target| {
                let reason = target.reason_to_give_up(self.loss_timeout, now)?;
                Some((reason, target.oldest(), target))
            })
            .collect();
        found.sort_by_key(|(reason, oldest, _)| (*reason, *oldest));
        for (_, _, target) in found.into_iter().rev() {
            self.add_candidate(target);
        }
    }

    /// `target` is the next one to be used.
    fn add_candidate(&self, target: &Rc<Waiting>) {
        if !target.is_candidate.replace(true) {
            self.candidates.borrow_mut().push_front(target.clone());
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

    /// The reply to a request sent at `since` arrived. Returns whether earlier
    /// ones may give up because of that.
    fn answered(&self, since: Instant, margin: Duration) -> bool {
        let now = Instant::now();
        let took = now - since;
        let usual = self.usual_wait.get();
        let usual = usual.map_or(took, |usual| (7 * usual + took) / 8);
        self.usual_wait.set(Some(usual));
        self.longest_wait.set(self.longest_wait.get().max(took));
        self.answered_at.set(Some(now));
        let has_overtaken = self.oldest().is_some_and(|oldest| since >= oldest + margin);
        if has_overtaken {
            let mut evidence = self.evidence.borrow_mut();
            if evidence.len() == MAX_EVIDENCE {
                evidence.pop_front();
            }
            evidence.push_back(Evidence {
                since,
                may_give_up: GIVE_UP_PER_REPLY,
            });
        }
        has_overtaken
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

    /// Why the oldest request can give up, if it can.
    fn reason_to_give_up(&self, margin: Duration, now: Instant) -> Option<Reason> {
        let waited = now.saturating_duration_since(self.oldest()?);
        // Of no interest any more, and no more requests are sent that might be
        // answered before it.
        if self.retired.get() && waited >= margin {
            return Some(Reason::Retired);
        }
        if self.is_oldest_hopeless(margin, now) {
            return Some(Reason::Overtaken);
        }
        // This is no evidence, but the target may have come back meanwhile. One
        // request at a time finds out.
        self.is_silent(margin, now).then_some(Reason::Silent)
    }

    /// Whether a request sent `margin` after the oldest was answered already,
    /// and the oldest has waited longer than replies usually take.
    ///
    /// Without the second condition, some would give up when this process was
    /// held up for so long that it finds replies to very different requests at
    /// once, and does not get to see them in order.
    fn is_oldest_hopeless(&self, margin: Duration, now: Instant) -> bool {
        let Some(oldest) = self.oldest() else {
            return false;
        };
        let usual = self.usual_wait.get().unwrap_or_default();
        let is_overdue = now.saturating_duration_since(oldest) >= usual + usual / 2;
        let mut evidence = self.evidence.borrow_mut();
        // What does not concern the oldest does not concern later ones either.
        evidence.retain(|reply| reply.since >= oldest + margin);
        is_overdue && !evidence.is_empty()
    }

    /// The oldest request gives up because it is hopeless.
    fn use_evidence(&self) {
        let mut evidence = self.evidence.borrow_mut();
        let Some(reply) = evidence.front_mut() else {
            return;
        };
        reply.may_give_up -= 1;
        if reply.may_give_up == 0 {
            evidence.pop_front();
        }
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
        if self.waiting.answered(self.since, self.owner.loss_timeout) {
            self.owner.add_candidate(self.waiting);
        }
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

    /// One request is lost, and many replies show it. But they say nothing
    /// about requests that are sent after that.
    #[test]
    fn a_reply_only_speaks_against_requests_it_has_overtaken() {
        let (reclaimer, waiting) = setup();
        let lost = reclaimer.sent(&waiting);
        std::thread::sleep(MARGIN);
        for _ in 0..1000 {
            reclaimer.sent(&waiting).answered();
        }
        let later: Vec<_> = (0..100).map(|_| reclaimer.sent(&waiting)).collect();
        std::thread::sleep(MARGIN);
        reclaimer.sent(&waiting).answered();
        reclaimer.reclaim(100);
        assert!(!lost.told.is_pending());
        let gave_up = told(&later).iter().filter(|told| **told).count();
        assert_eq!(gave_up, GIVE_UP_PER_REPLY);
    }

    /// Many replies can be found at once, for example if this thread did not run
    /// for a while. But if they were not needed for long, they must not add up.
    #[test]
    fn several_replies_let_more_requests_give_up_than_one() {
        for (replies, count) in [(3, 3), (1000, MAX_EVIDENCE)] {
            let (reclaimer, waiting) = setup();
            let early: Vec<_> = (0..3000).map(|_| reclaimer.sent(&waiting)).collect();
            std::thread::sleep(MARGIN);
            for _ in 0..replies {
                reclaimer.sent(&waiting).answered();
            }
            reclaimer.reclaim(3000);
            let gave_up = told(&early).iter().filter(|told| **told).count();
            assert_eq!(gave_up, count * GIVE_UP_PER_REPLY);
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
    fn the_best_candidates_give_up_first() {
        let reclaimer = Reclaimer::new(MARGIN);
        let addr = |port| SocketAddr::from(([127, 0, 0, 1], port));
        let targets: Vec<_> = (0..4).map(|port| reclaimer.waiting(addr(port))).collect();
        let mut requests = Vec::new();
        for target in &targets {
            requests.push(reclaimer.sent(target));
            std::thread::sleep(Duration::from_millis(1));
        }
        std::thread::sleep(MARGIN);
        reclaimer.sent(&targets[2]).answered();
        // Although a search has just taken place, this leads to another one.
        let long_after = Instant::now() + Duration::from_secs(60);
        reclaimer.next_search.set(Some(long_after));
        reclaimer.retain(|target| *target != addr(3));
        // Removed, overtaken, and silent for the longest time.
        for (needed, order) in [
            (1, [false, false, false, true]),
            (2, [false, false, true, true]),
            (3, [true, false, true, true]),
            (4, [true; 4]),
            (5, [true; 4]),
        ] {
            reclaimer.reclaim(needed);
            assert_eq!(told(&requests), order);
        }
    }

    /// With many targets, a request that cannot be sent must not cost a look at
    /// each of them.
    #[test]
    fn a_search_is_not_repeated_at_once() {
        let reclaimer = Reclaimer::new(Duration::from_secs(60));
        let addr = |i: u16| SocketAddr::from(([127, 0, 0, 1], i));
        let targets: Vec<_> = (0..1000).map(|i| reclaimer.waiting(addr(i))).collect();
        let _requests: Vec<_> = targets.iter().map(|t| reclaimer.sent(t)).collect();
        let (mut searches, mut last) = (0, None);
        let start = Instant::now();
        for _ in 0..10_000 {
            reclaimer.reclaim(1);
            let next = reclaimer.next_search.get();
            searches += usize::from(next != last);
            last = next;
        }
        // One takes 10 ms with all these targets.
        let most = 1 + start.elapsed().as_millis() / 10;
        assert!((1..=most as usize).contains(&searches), "{searches}");
    }

    /// Not even if a search has just found nothing.
    #[test]
    fn a_reply_that_overtook_others_has_an_effect_at_once() {
        let (reclaimer, waiting) = setup();
        let early = reclaimer.sent(&waiting);
        std::thread::sleep(MARGIN);
        waiting.answered_at.set(Some(Instant::now()));
        let late = reclaimer.sent(&waiting);
        reclaimer.reclaim(1);
        let long_after = Instant::now() + Duration::from_secs(60);
        reclaimer.next_search.set(Some(long_after));
        reclaimer.reclaim(1);
        assert!(early.told.is_pending());
        late.answered();
        reclaimer.reclaim(1);
        assert!(!early.told.is_pending());
        assert_eq!(reclaimer.next_search.get(), Some(long_after));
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
