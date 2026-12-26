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
use std::future::{poll_fn, Future};
use std::net::SocketAddr;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Once;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use crate::oneshot::{oneshot, Receiver, Sender};
use crate::reply_times::ReplyTimes;
use crate::within::finish;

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

/// The usual share of lost requests is that of the latest ones, but of at least
/// this many if there were so many.
const USUAL_LOSS_OF: f64 = 256.0;

/// So many requests are assumed to have been answered before the first lost ones.
/// With half as many, it takes 8 lost requests in a row to notice an outage, and
/// with 8 sockets there may be fewer. With more, a target that loses 20 % of all
/// requests at random seems to have an outage.
///
/// With fewer than 20 sockets and any of these values, a target near its limit may
/// not recover from an outage that is clearly longer than the loss timeout. In the
/// silence, 16 requests give up in that time, one by one, and others are sent. So
/// all that hold a socket at the end were sent lately, and the first reply does not
/// show that they are lost.
const ASSUMED_ANSWERED: f64 = 128.0;

/// Something else than the usual losses has to be this much more likely as the
/// cause of a stretch of lost requests: e^11, or 60,000 times. As the stretch
/// can begin at each lost request, it is that much times their number.
const UNUSUAL_LOSS: f64 = 11.0;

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
    /// When the first reply after the last silence arrived.
    resumed_at: Cell<Option<Instant>>,
    pub(crate) replies: Rc<ReplyTimes>,
    /// When a request last had to give up without evidence.
    probed_at: Cell<Option<Instant>>,
    /// How many requests were sent so far.
    sent: Cell<u64>,
    /// When a reply last overtook others.
    overtaken_at: Cell<Option<Instant>>,
    /// How many got no reply so far.
    lost: Cell<u64>,
    usual_loss: Cell<UsualLoss>,
    /// The latest one that was too large to be sent at once.
    backlog: Cell<Option<Backlog>>,
    /// No longer a target of the test.
    retired: Cell<bool>,
    /// Whether this is one of the candidates.
    is_candidate: Cell<bool>,
}

/// Which share of the requests gets lost.
#[derive(Clone, Copy, Default)]
struct UsualLoss {
    /// How many were sent and lost before those that this considers next.
    until: (u64, u64),
    sent: f64,
    lost: f64,
}

impl UsualLoss {
    /// Of the first `sent` requests to the target, `lost` got no reply.
    fn update(&mut self, sent: u64, lost: u64) {
        let forget = (USUAL_LOSS_OF / self.sent).min(1.0);
        let more = |now: u64, before: u64| now.saturating_sub(before) as f64;
        self.sent = self.sent * forget + more(sent, self.until.0);
        self.lost = self.lost * forget + more(lost, self.until.1);
        self.until = (sent, lost);
    }

    /// At the first look, `sent` requests have ended, `lost` of them without a
    /// reply. That can be the beginning of a test or of an outage, so nothing can
    /// be learned from them. Assume that some were answered before.
    fn unknown(sent: u64, lost: u64) -> Self {
        Self {
            until: (sent, lost),
            sent: ASSUMED_ANSWERED,
            lost: 0.0,
        }
    }

    /// Considering how much the share of so few can be off.
    fn at_most(&self) -> f64 {
        let error = 1.0 / (self.sent + 1.0).sqrt();
        ((self.lost + 1.0) / (self.sent + 2.0) + error).min(0.95)
    }
}

/// A reply to a request that was sent much later than others that still wait.
struct Evidence {
    /// When that request was sent.
    since: Instant,
    /// How many of the others may still give up because of it.
    may_give_up: usize,
}

/// Requests that queued up while others got no reply and held all sockets.
#[derive(Clone, Copy)]
struct Backlog {
    /// They have waited since before this time.
    until: Instant,
    /// How many of them can still be sent.
    may_send: u64,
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
    /// How many requests to the target were sent before.
    number: u64,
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
    is_answered: bool,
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
        self.sent_at(waiting, netanvil_clock::now())
    }

    fn sent_at<'a>(&'a self, waiting: &'a Rc<Waiting>, since: Instant) -> GiveUp<'a> {
        let (give_up, told) = oneshot();
        waiting.push(since, give_up);
        self.in_flight.set(self.in_flight.get() + 1);
        self.reclaim_at(self.excess(), since);
        GiveUp {
            owner: self,
            waiting,
            since,
            told,
            is_answered: false,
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
        if needed > self.giving_up.get() {
            self.reclaim_at(needed, netanvil_clock::now());
        }
    }

    fn reclaim_at(&self, needed: usize, now: Instant) {
        if needed <= self.giving_up.get() {
            return;
        }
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
    fn push(&self, since: Instant, give_up: Sender<()>) {
        self.replies.sent(since);
        let number = self.sent.get();
        self.sent.set(number + 1);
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
        queue.push_back(Entry {
            since,
            number,
            give_up,
        });
    }

    /// The reply to a request sent at `since` arrived. Returns whether earlier
    /// ones may give up because of that.
    fn answered(&self, since: Instant, margin: Duration, now: Instant) -> bool {
        let usual = self.replies.usual_wait.get();
        let was_silent =
            self.replies.silence(now) >= usual.map_or(margin, |usual| 2 * usual).max(margin / 2);
        if was_silent || self.resumed_at.get().is_none() {
            self.resumed_at.set(Some(now));
        }
        self.replies.answered(since, now);
        self.answered_at.set(Some(now));
        // If the target had only stopped, it now answers all that arrived meanwhile,
        // and maybe not quite in order. So none of these is lost because another
        // one was a little faster. One that was sent since then is evidence.
        let was_working = self.resumed_at.get().is_some_and(|at| since >= at);
        let has_overtaken =
            was_working && self.oldest().is_some_and(|oldest| since >= oldest + margin);
        if has_overtaken {
            let is_recent = |at| now.saturating_duration_since(at) < margin / 2;
            if !self.overtaken_at.replace(Some(now)).is_some_and(is_recent) {
                self.limit_backlog(since, margin, now);
            }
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

    /// For a while no request could be given up, and now the reply to one sent at
    /// `since` shows that many are lost. Their sockets are free in a moment.
    ///
    /// If they held all sockets, a backlog has built up meanwhile. To send it at
    /// once would be a burst, and if that is more than the target can take, the
    /// requests of the burst get lost and hold all sockets next. This would go on
    /// for ever, even if the target could easily take the rate of the test.
    ///
    /// It probably began with such a burst, or an outage, if at some time so many
    /// got lost that the usual losses do not explain it. Then only send as many as
    /// were answered at that time. A target that loses a share of the requests at
    /// random, even a large one, does not need this, and would only lose more.
    fn limit_backlog(&self, since: Instant, margin: Duration, now: Instant) {
        let usual = self.replies.usual_wait.get().unwrap_or_default();
        let is_overdue = |e: &&Entry| {
            e.since + margin / 2 <= since && now.saturating_duration_since(e.since) >= 2 * usual
        };
        let queue = self.queue.borrow();
        // All before the oldest one have ended.
        let ended = queue.front().map_or(self.sent.get(), |e| e.number);
        let mut usual_loss = self.usual_loss.get();
        if usual_loss.sent > 0.0 {
            usual_loss.update(ended, self.lost.get());
        } else {
            usual_loss = UsualLoss::unknown(ended, self.lost.get());
        }
        self.usual_loss.set(usual_loss);
        let overdue = queue.iter().take_while(is_overdue);
        let lost = overdue.filter(|e| !e.give_up.is_abandoned());
        // How much more likely each request is if the target answered only a fifth
        // as many as usual at that time. Find the stretch with the largest sum.
        let loss = usual_loss.at_most();
        let for_lost = ((1.0 - (1.0 - loss) / 5.0) / loss).ln();
        let for_answered = -(5.0_f64.ln());
        let mut candidates = 0_u32;
        let mut previous = None;
        let (mut sum, mut answered) = (0.0, 0);
        let (mut largest, mut may_send) = (0.0, 0);
        for number in lost.map(|e| e.number) {
            let between = previous.map_or(0, |previous| number - previous - 1);
            previous = Some(number);
            sum += between as f64 * for_answered;
            answered += between;
            if sum <= 0.0 {
                (sum, answered) = (0.0, 0);
            }
            sum += for_lost;
            candidates += 1;
            if sum > largest {
                (largest, may_send) = (sum, answered);
            }
        }
        if candidates > 0 && largest >= UNUSUAL_LOSS + f64::from(candidates).ln() {
            let until = now;
            self.backlog.set(Some(Backlog { until, may_send }));
        }
    }

    /// Whether a request that has waited for a socket `since` then, and could
    /// have one now, must not be sent because it belongs to a backlog that is
    /// too large. Otherwise it counts as sent.
    pub(crate) fn turns_away(&self, since: Instant) -> bool {
        let Some(mut backlog) = self.backlog.get().filter(|b| since < b.until) else {
            return false;
        };
        let is_too_much = backlog.may_send == 0;
        backlog.may_send = backlog.may_send.saturating_sub(1);
        self.backlog.set(Some(backlog));
        is_too_much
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
        let usual = self.replies.usual_wait.get().unwrap_or_default();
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
        let usual = self.replies.usual_wait.get();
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
    /// Wait for the reply until the request has to give up, and return after how long
    /// if it does.
    ///
    /// A reply that has arrived by then counts. If another task receives the replies,
    /// `receive` hands over what that task has not got to yet.
    pub async fn unless<F: Future>(
        &mut self,
        mut reply: Pin<&mut F>,
        receive: impl FnMut(),
    ) -> Result<F::Output, Duration> {
        let after = poll_fn(|cx| match reply.as_mut().poll(cx) {
            Poll::Ready(reply) => Poll::Ready(Ok(reply)),
            Poll::Pending => Pin::new(&mut *self).poll(cx).map(Err),
        })
        .await;
        match after {
            Ok(reply) => Ok(reply),
            Err(after) => finish(reply, receive).await.ok_or(after),
        }
    }

    /// The reply arrived.
    pub fn answered(self) {
        self.answered_at(netanvil_clock::now());
    }

    fn answered_at(mut self, now: Instant) {
        self.is_answered = true;
        let margin = self.owner.loss_timeout;
        if self.waiting.answered(self.since, margin, now) {
            self.owner.add_candidate(self.waiting);
        }
    }
}

impl Future for GiveUp<'_> {
    type Output = Duration;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Duration> {
        let since = self.since;
        Pin::new(&mut self.told)
            .poll(cx)
            .map(|_| netanvil_clock::since(since))
    }
}

impl Drop for GiveUp<'_> {
    fn drop(&mut self) {
        self.owner.in_flight.set(self.owner.in_flight.get() - 1);
        if !self.is_answered {
            self.waiting.lost.set(self.waiting.lost.get() + 1);
        }
        if !self.told.is_pending() {
            self.owner.giving_up.set(self.owner.giving_up.get() - 1);
        } else if !self.is_answered {
            self.waiting.replies.not_answered();
        }
    }
}

#[cfg(test)]
#[path = "reclaim_simulation.rs"]
mod simulation;

#[cfg(test)]
mod tests {
    use super::*;
    use netanvil_clock::{blocking, sim::Sim};

    const MARGIN: Duration = Duration::from_millis(20);

    /// A clock on which waiting takes no time. Every look at it takes a moment,
    /// though: a reply comes later than its request was sent, never at the same
    /// instant.
    fn sim() -> Sim {
        Sim::start().read_cost(Duration::from_nanos(100))
    }

    fn setup() -> (Reclaimer, Rc<Waiting>) {
        let reclaimer = Reclaimer::new(MARGIN);
        let waiting = reclaimer.waiting("127.0.0.1:1".parse().unwrap());
        (reclaimer, waiting)
    }

    #[test]
    fn answered_requests_do_not_pile_up_behind_a_lost_one() {
        let _sim = sim();
        let (reclaimer, waiting) = setup();
        let _lost = reclaimer.sent(&waiting);
        for _ in 0..100_000 {
            drop(reclaimer.sent(&waiting));
        }
        assert!(waiting.queue.borrow().len() <= 128);
        assert!(waiting.oldest().is_some());
    }

    /// The target answers a request, so it is not silent any more.
    fn is_working(reclaimer: &Reclaimer, waiting: &Rc<Waiting>) {
        reclaimer.sent(waiting).answered();
    }

    /// It answers all of them now, but the last one a little before the others.
    #[test]
    fn requests_are_not_lost_because_the_target_stopped_for_a_moment() {
        let _sim = sim();
        let (reclaimer, waiting) = setup();
        waiting.usual_loss.set(losing(0.0).usual_loss.get());
        is_working(&reclaimer, &waiting);
        let early: Vec<_> = (0..100).map(|_| reclaimer.sent(&waiting)).collect();
        blocking::sleep(MARGIN);
        let late: Vec<_> = (0..3).map(|_| reclaimer.sent(&waiting)).collect();
        late.into_iter().for_each(GiveUp::answered);
        reclaimer.reclaim(100);
        assert!(waiting.backlog.get().is_none());
        assert_eq!(told(&early), [false; 100]);
        // They would have been answered before this one.
        is_working(&reclaimer, &waiting);
        reclaimer.reclaim(100);
        assert!(waiting.backlog.get().is_some());
        assert!(told(&early)[0]);
    }

    #[test]
    fn only_requests_overtaken_by_others_are_given_up() {
        let _sim = sim();
        let (reclaimer, waiting) = setup();
        let early: Vec<_> = (0..4).map(|_| reclaimer.sent(&waiting)).collect();
        // Overtaken, but by too little.
        reclaimer.sent(&waiting).answered();
        reclaimer.reclaim(4);
        assert!(early.iter().all(|r| r.told.is_pending()));

        blocking::sleep(MARGIN);
        let late = reclaimer.sent(&waiting);
        // In time, and in order: the server is just slow.
        waiting.answered_at.set(Some(netanvil_clock::now()));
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
        let _sim = sim();
        let (reclaimer, waiting) = setup();
        let start = netanvil_clock::now();
        waiting.replies.usual_wait.set(Some(MARGIN * 100));
        let _in_time = reclaimer.sent(&waiting);
        blocking::sleep(MARGIN);
        is_working(&reclaimer, &waiting);
        reclaimer.sent(&waiting).answered();
        let usual = waiting.replies.usual_wait.get().unwrap();
        let hopeless_after = |wait| waiting.is_oldest_hopeless(MARGIN, start + wait);
        assert!(!hopeless_after(usual));
        assert!(hopeless_after(usual * 2));
    }

    #[test]
    fn a_single_reply_makes_only_some_give_up() {
        let _sim = sim();
        let (reclaimer, waiting) = setup();
        let early: Vec<_> = (0..100).map(|_| reclaimer.sent(&waiting)).collect();
        // In order, so these say nothing.
        for _ in 0..10 {
            reclaimer.sent(&waiting).answered();
        }
        blocking::sleep(MARGIN);
        for replies in 1..=3 {
            reclaimer.sent(&waiting).answered();
            reclaimer.reclaim(100);
            let gave_up = told(&early).iter().filter(|told| **told).count();
            assert_eq!(gave_up, replies * GIVE_UP_PER_REPLY);
        }
    }

    /// A target that has lost `usual` of many requests until now.
    fn losing(usual: f64) -> Waiting {
        let waiting = Waiting::default();
        waiting.usual_loss.set(UsualLoss {
            sent: USUAL_LOSS_OF,
            lost: USUAL_LOSS_OF * usual,
            ..Default::default()
        });
        waiting
    }

    /// The same after `sent` requests, one per ms, of which those with a `true`
    /// are lost, and one more 100 ms later that was just answered.
    fn after_losses(
        usual: f64,
        sent: usize,
        mut is_lost: impl FnMut(usize) -> bool,
    ) -> (Waiting, Instant) {
        let waiting = losing(usual);
        let start = netanvil_clock::now();
        for i in 0..sent {
            let (give_up, told) = oneshot();
            waiting.push(start + Duration::from_millis(i as u64), give_up);
            if is_lost(i) {
                std::mem::forget(told);
            }
        }
        let since = start + Duration::from_millis(sent as u64 + 100);
        waiting.limit_backlog(since, MARGIN, since);
        (waiting, since)
    }

    /// How many of 1000 requests that have waited since `since` are sent.
    fn sent_of_backlog(waiting: &Waiting, since: Instant) -> usize {
        (0..1000).filter(|_| !waiting.turns_away(since)).count()
    }

    #[test]
    fn a_backlog_is_limited_after_a_burst_of_losses() {
        let _sim = sim();
        const MS: Duration = Duration::from_millis(1);
        // 80 of them are lost, and this many between them were answered.
        for (sent, step, answered) in [(80, 1, 0), (120, 3, 40), (159, 2, 79)] {
            // `step` 3: two of three are lost, 2: one of two.
            let is_lost = |i: usize| step == 1 || i % step != 1;
            let (waiting, now) = after_losses(0.0, sent, is_lost);
            let sent = sent_of_backlog(&waiting, now - MS);
            assert!(sent.abs_diff(answered) <= 1, "{step}: {sent}");
            // This one did not have to wait for the lost ones.
            assert!(!waiting.turns_away(now));
        }
    }

    #[test]
    fn a_burst_of_losses_is_found_among_others() {
        let _sim = sim();
        let is_lost = |i: usize| i.is_multiple_of(10) || (500..600).contains(&i);
        let (waiting, now) = after_losses(0.1, 1000, is_lost);
        assert_eq!(sent_of_backlog(&waiting, now - MARGIN), 0);
    }

    #[test]
    fn a_backlog_is_sent_if_the_target_only_loses_some_requests() {
        let _sim = sim();
        for (sent, step) in [(80, 10), (1000, 5), (1000, 3)] {
            let usual = 1.0 / step as f64;
            let (waiting, now) = after_losses(usual, sent, |i| i.is_multiple_of(step));
            assert_eq!(sent_of_backlog(&waiting, now - MARGIN), 1000, "{step}");
        }
        // Too few to tell.
        let (waiting, now) = after_losses(0.0, 3, |_| true);
        assert_eq!(sent_of_backlog(&waiting, now - MARGIN), 1000);
        // These are not, but it may always lose that many.
        let (waiting, now) = after_losses(0.9, 30, |_| true);
        assert_eq!(sent_of_backlog(&waiting, now - MARGIN), 1000);
        let unknown = Waiting::default().usual_loss.get().at_most();
        assert_eq!(unknown, 0.95);
    }

    /// However many get lost, and wherever the last one is.
    #[test]
    fn random_losses_do_not_limit_the_backlog() {
        let _sim = sim();
        use rand::{Rng, SeedableRng};
        let mut rng = rand::rngs::SmallRng::seed_from_u64(1);
        for percent in [1, 10, 20, 40, 60] {
            let share = f64::from(percent) / 100.0;
            for lost in (4..=8).chain([16, 32, 100]) {
                for _ in 0..50 {
                    let mut left = lost;
                    let mut sequence = Vec::new();
                    while left > 0 {
                        let is_lost = rng.gen_bool(share);
                        left -= usize::from(is_lost);
                        sequence.push(is_lost);
                    }
                    let sent = sequence.len();
                    let (waiting, _) = after_losses(share, sent, |i| sequence[i]);
                    assert!(waiting.backlog.get().is_none(), "{percent} %: {sequence:?}");
                }
            }
        }
    }

    #[test]
    fn requests_that_can_still_be_answered_do_not_limit_the_backlog() {
        let _sim = sim();
        let waiting = losing(0.0);
        let start = netanvil_clock::now();
        waiting.replies.usual_wait.set(Some(MARGIN * 2));
        let pending: Vec<_> = (0..100).map(|_| oneshot()).collect();
        let _told: Vec<_> = pending
            .into_iter()
            .map(|(give_up, told)| {
                waiting.push(start, give_up);
                told
            })
            .collect();
        let limited_at = |since: Instant, now: Instant| {
            waiting.limit_backlog(since, MARGIN, now);
            waiting.backlog.take().is_some()
        };
        // Not overdue, or sent at the same time as the one that was answered.
        assert!(!limited_at(start + MARGIN, start + MARGIN * 3));
        assert!(!limited_at(start, start + MARGIN * 5));
        assert!(limited_at(start + MARGIN, start + MARGIN * 5));
    }

    /// The requests that give up now were lost long ago, and the next reply says
    /// the same about the rest of them.
    #[test]
    fn only_the_first_of_several_replies_limits_the_backlog() {
        let _sim = sim();
        let (reclaimer, waiting) = setup();
        waiting.usual_loss.set(losing(0.0).usual_loss.get());
        let _lost: Vec<_> = (0..100).map(|_| reclaimer.sent(&waiting)).collect();
        blocking::sleep(MARGIN);
        is_working(&reclaimer, &waiting);
        reclaimer.sent(&waiting).answered();
        assert!(waiting.backlog.take().is_some());
        reclaimer.sent(&waiting).answered();
        assert!(waiting.backlog.take().is_none());
        blocking::sleep(MARGIN / 2);
        is_working(&reclaimer, &waiting);
        reclaimer.sent(&waiting).answered();
        assert!(waiting.backlog.take().is_some());
    }

    /// One request is lost, and many replies show it. But they say nothing
    /// about requests that are sent after that.
    #[test]
    fn a_reply_only_speaks_against_requests_it_has_overtaken() {
        let _sim = sim();
        let (reclaimer, waiting) = setup();
        let lost = reclaimer.sent(&waiting);
        blocking::sleep(MARGIN);
        for _ in 0..1000 {
            reclaimer.sent(&waiting).answered();
        }
        let later: Vec<_> = (0..100).map(|_| reclaimer.sent(&waiting)).collect();
        blocking::sleep(MARGIN);
        is_working(&reclaimer, &waiting);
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
        let _sim = sim();
        for (replies, count) in [(3, 3), (1000, MAX_EVIDENCE)] {
            let (reclaimer, waiting) = setup();
            let early: Vec<_> = (0..3000).map(|_| reclaimer.sent(&waiting)).collect();
            blocking::sleep(MARGIN);
            is_working(&reclaimer, &waiting);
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
        let _sim = sim();
        let (reclaimer, waiting) = setup();
        reclaimer.set_in_flight_limit(Some(4)); // so 3 may wait
        let mut early: Vec<_> = (0..2).map(|_| reclaimer.sent(&waiting)).collect();
        blocking::sleep(MARGIN);
        is_working(&reclaimer, &waiting);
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
        let _sim = sim();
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
        blocking::sleep(MARGIN);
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
        blocking::sleep(MARGIN);
        assert!(!other.is_oldest_hopeless(MARGIN, netanvil_clock::now()));
        drop(request);
    }

    #[test]
    fn the_best_candidates_give_up_first() {
        let _sim = sim();
        let reclaimer = Reclaimer::new(MARGIN);
        let addr = |port| SocketAddr::from(([127, 0, 0, 1], port));
        let targets: Vec<_> = (0..4).map(|port| reclaimer.waiting(addr(port))).collect();
        let mut requests = Vec::new();
        for target in &targets {
            requests.push(reclaimer.sent(target));
            blocking::sleep(Duration::from_millis(1));
        }
        blocking::sleep(MARGIN);
        is_working(&reclaimer, &targets[2]);
        reclaimer.sent(&targets[2]).answered();
        // Although a search has just taken place, this leads to another one.
        let long_after = netanvil_clock::now() + Duration::from_secs(60);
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
        let _sim = sim();
        let reclaimer = Reclaimer::new(Duration::from_secs(60));
        let addr = |i: u16| SocketAddr::from(([127, 0, 0, 1], i));
        let targets: Vec<_> = (0..1000).map(|i| reclaimer.waiting(addr(i))).collect();
        let _requests: Vec<_> = targets.iter().map(|t| reclaimer.sent(t)).collect();
        let (mut searches, mut last) = (0, None);
        let start = netanvil_clock::now();
        for _ in 0..10_000 {
            reclaimer.reclaim(1);
            let next = reclaimer.next_search.get();
            searches += usize::from(next != last);
            last = next;
        }
        // One takes 10 ms with all these targets.
        let most = 1 + netanvil_clock::since(start).as_millis() / 10;
        assert!((1..=most as usize).contains(&searches), "{searches}");
    }

    /// Not even if a search has just found nothing.
    #[test]
    fn a_reply_that_overtook_others_has_an_effect_at_once() {
        let _sim = sim();
        let (reclaimer, waiting) = setup();
        let early = reclaimer.sent(&waiting);
        blocking::sleep(MARGIN);
        is_working(&reclaimer, &waiting);
        let late = reclaimer.sent(&waiting);
        reclaimer.reclaim(1);
        let long_after = netanvil_clock::now() + Duration::from_secs(60);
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
        let _sim = sim();
        let (reclaimer, waiting) = setup();
        let requests: Vec<_> = (0..4).map(|_| reclaimer.sent(&waiting)).collect();
        let told = || requests.iter().filter(|r| !r.told.is_pending()).count();
        reclaimer.reclaim(4);
        assert_eq!(told(), 0);
        for probes in 1..3 {
            blocking::sleep(MARGIN);
            reclaimer.reclaim(4);
            reclaimer.reclaim(4);
            assert_eq!(told(), probes);
        }
    }

    /// If replies are fast, there is no point in waiting for long to see that a
    /// probe is lost as well.
    #[test]
    fn a_fast_target_is_probed_more_often() {
        let _sim = sim();
        let margin = Duration::from_millis(160);
        for (usual, patience) in [(1, 10), (15, 60), (100, 160)] {
            let (usual, patience) = (
                Duration::from_millis(usual),
                Duration::from_millis(patience),
            );
            let waiting = Waiting::default();
            let start = netanvil_clock::now();
            waiting.replies.usual_wait.set(Some(usual));
            waiting.answered_at.set(Some(start));
            let (give_up, _told) = oneshot();
            waiting.push(start, give_up);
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
        let _sim = sim();
        let (reclaimer, waiting) = setup();
        assert_eq!(waiting.replies.usual_wait.get(), None);
        let first = reclaimer.sent(&waiting);
        blocking::sleep(Duration::from_millis(40));
        first.answered();
        let slow = waiting.replies.usual_wait.get().unwrap();
        assert!(slow >= Duration::from_millis(40));
        for _ in 0..50 {
            reclaimer.sent(&waiting).answered();
        }
        assert!(waiting.replies.usual_wait.get().unwrap() < slow / 4);
    }
}
