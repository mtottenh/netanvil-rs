//! The wait of one request for a connection, and whether it leaves enough time
//! for the reply.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use netanvil_types::{ClientError, ExecutionError};

use crate::probe::Probe;
use crate::reply_times::ReplyTimes;

/// Decides about a request that has to wait for one of a limited number of
/// connections, and lets the ones after it learn from how it ends.
///
/// This is for any pool that keeps a [`ReplyTimes`] per target and a queue of
/// requests. For each request, it calls
///
/// 1. [`begins`](Self::begins) before the request joins the queue,
/// 2. [`ends`](Self::ends) when it got a connection, or permission to open one,
///    and passes that on to the next in line if this fails,
/// 3. [`has_connection`](Self::has_connection) in any case, whether the request
///    had to wait or not,
/// 4. [`may_send`](Self::may_send) once a new connection is open,
/// 5. [`is_over`](Self::is_over) once the request has succeeded or failed.
///
/// The first two say when the queue has to be served out of order once.
pub struct ConnectionWait {
    /// Start of the request.
    start: Instant,
    timeout: Cell<Duration>,
    /// `None` if it did not have to wait.
    queue: Cell<Option<Queue>>,
    /// Those of the target, once they are of interest.
    replies: RefCell<Option<Rc<ReplyTimes>>>,
    has_connection: Cell<bool>,
    /// Whether it was sent after a wait because the time that was left should be
    /// enough for a reply, and not because too little was known.
    had_enough_time: Cell<bool>,
    probe: RefCell<Option<Probe>>,
}

#[derive(Clone, Copy)]
struct Queue {
    limit: usize,
    since: Instant,
    /// `None` while waiting.
    left: Option<Instant>,
    /// The earlier waits of a request that has to wait again.
    before: Duration,
}

/// Who gets the next free connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum Next {
    /// Nothing changes: the request that has waited longest.
    Oldest,
    /// The one that has waited for the shortest time, once. It has nearly all of
    /// its time left, and finds out whether the target became slower.
    Newest,
}

impl From<bool> for Next {
    fn from(newest: bool) -> Self {
        match newest {
            true => Self::Newest,
            false => Self::Oldest,
        }
    }
}

impl ConnectionWait {
    /// For a request that starts now and may take as long as `timeout`.
    pub fn new(timeout: Duration) -> Self {
        Self {
            start: netanvil_clock::now(),
            timeout: Cell::new(timeout),
            queue: Cell::new(None),
            replies: RefCell::default(),
            has_connection: Cell::new(false),
            had_enough_time: Cell::new(false),
            probe: RefCell::default(),
        }
    }

    /// When the request started.
    pub fn start(&self) -> Instant {
        self.start
    }

    /// Fails if the timeout has passed. What is there already is looked at before a
    /// request ends, but nothing new must begin: nobody would wait for the reply.
    ///
    /// To be called before the request is sent, if there was anything to wait for since
    /// it started or since [`ends`](Self::ends).
    pub fn may_send(&self, now: Instant) -> Result<(), ExecutionError> {
        match self.is_out_of_time(now) {
            true => Err(self.timed_out().unwrap_or(ExecutionError::Timeout)),
            false => Ok(()),
        }
    }

    fn is_out_of_time(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.start) >= self.timeout.get()
    }

    pub(crate) fn timeout(&self) -> Duration {
        self.timeout.get()
    }

    pub(crate) fn set_timeout(&self, timeout: Duration) {
        self.timeout.set(timeout);
    }

    /// All `limit` connections to the target are taken, so the request waits.
    /// [`Next::Newest`] applies to the queue with this request.
    pub fn begins(&self, limit: usize, replies: &Rc<ReplyTimes>) -> Next {
        self.is_for(replies);
        let now = netanvil_clock::now();
        self.queue.set(Some(Queue {
            limit,
            since: now,
            left: None,
            before: self.waited(),
        }));
        replies.is_first_try(self.timeout.get(), now).into()
    }

    /// The request can have a connection.
    ///
    /// Fails if the time that is left is probably not enough for a reply. The
    /// request must not be sent then. It would keep the connection from requests
    /// that can still be answered, and cost the connection when it times out.
    ///
    /// In doubt, it is sent, for example before there were a few replies. Those
    /// that waited longest would have had the highest latency. So a target must
    /// not look fast because they are missing, after it was slow for a moment.
    pub fn ends(&self, replies: &Rc<ReplyTimes>) -> Result<Next, ExecutionError> {
        let now = netanvil_clock::now();
        self.left_at(now);
        let timeout = self.timeout.get();
        let waited = now - self.start;
        let needed = replies.probes.time_to_reply(timeout, now);
        self.had_enough_time.set(!needed.is_zero());
        // Its time can be over even if nothing is known about the target.
        if self.is_out_of_time(now) || timeout - waited < needed {
            self.is_for(replies);
            return Err(self.timed_out().unwrap_or(ExecutionError::Timeout));
        }
        // As long as nobody waits for long, each request has enough time to
        // find out that replies take longer, and all can keep their turn.
        let has_waited_long = waited > timeout / 8;
        Ok((has_waited_long && replies.selects_sample(timeout, now)).into())
    }

    /// The wait is over.
    pub(crate) fn left(&self) {
        self.left_at(netanvil_clock::now());
    }

    fn left_at(&self, now: Instant) {
        if let Some(queue) = self.queue.get() {
            self.queue.set(Some(Queue {
                left: Some(now),
                ..queue
            }));
        }
    }

    /// The request goes to the target with these replies.
    fn is_for(&self, replies: &Rc<ReplyTimes>) {
        let mut known = self.replies.borrow_mut();
        if !known
            .as_ref()
            .is_some_and(|known| Rc::ptr_eq(known, replies))
        {
            *known = Some(replies.clone());
        }
    }

    /// Whether the time that is left is enough for the target to reply, judging
    /// by its latest replies. If not, sending the request would only make the
    /// target look bad.
    pub(crate) fn can_be_answered(&self, replies: &Rc<ReplyTimes>) -> bool {
        self.is_for(replies);
        let timeout = self.timeout.get();
        let needed = replies.time_to_reply(timeout);
        self.had_enough_time.set(!needed.is_zero());
        netanvil_clock::since(self.start) + needed <= timeout
    }

    /// The request uses a connection from now on, or opens one. Others can
    /// expect to need as long as it does from here.
    pub fn has_connection(&self, replies: &Rc<ReplyTimes>) {
        let since = self.served_at();
        replies.sent(since);
        self.is_for(replies);
        self.probe.replace(Probe::start(replies, since));
        self.has_connection.set(true);
    }

    /// The request ended `now`, with an error or without.
    pub fn is_over(&self, error: Option<&ExecutionError>, now: Instant) {
        if !self.has_connection.replace(false) {
            return;
        }
        let probe = self.probe.take();
        let replies = self.replies.borrow();
        let Some(replies) = &*replies else { return };
        match error {
            // The latter is an error that the target replied with.
            None | Some(ExecutionError::Other(_)) => {
                let since = self.served_at();
                replies.answered(since, now);
                match probe {
                    Some(probe) => probe.answered(now),
                    None => replies.probes.answered_another(since, now),
                }
            }
            Some(
                ExecutionError::Timeout
                | ExecutionError::TimedOut(_)
                | ExecutionError::Client(ClientError::PoolExhausted { .. }),
            ) => replies.not_answered(),
            // A connection that fails says nothing about how long replies take.
            Some(_) => {}
        }
    }

    /// How long the request has waited for a connection, in total.
    pub fn waited(&self) -> Duration {
        self.queue.get().map_or(Duration::ZERO, |queue| {
            queue.before + (queue.left.unwrap_or_else(netanvil_clock::now) - queue.since)
        })
    }

    /// The error of a request that timed out because of its wait. `None` if the
    /// target is to blame.
    pub fn timed_out(&self) -> Option<ExecutionError> {
        self.was_cut_short().then(|| self.exhausted())
    }

    /// Whether the client itself may be to blame if no reply arrived until now:
    /// the request spent so much of the timeout waiting for a connection that
    /// this says nothing about the target.
    pub fn was_cut_short(&self) -> bool {
        let Some(queue) = self.queue.get() else {
            return false;
        };
        let (timeout, now) = (self.timeout.get(), netanvil_clock::now());
        let replies = self.replies.borrow();
        // It has kept all connections busy, so the wait is its fault too.
        if replies.as_ref().is_some_and(|r| r.is_dead(timeout, now)) {
            return false;
        }
        let Some(sent) = queue.left else {
            return true;
        };
        // The timeout may be noticed late. That is no time to count on.
        let end = self.start.checked_add(timeout);
        let now = end.map_or(now, |end| now.min(end));
        match &*replies {
            Some(replies) if !replies.slowest_reply().is_zero() => {
                !replies.has_lost(sent, self.had_enough_time.get(), timeout, now)
            }
            // With less than that, the timeout says nothing.
            _ => now.saturating_duration_since(sent) < timeout / 2,
        }
    }

    fn exhausted(&self) -> ExecutionError {
        let limit = self.queue.get().map_or(0, |queue| queue.limit);
        ClientError::PoolExhausted { limit }.into()
    }

    /// When the request got its connection, or began to connect.
    fn served_at(&self) -> Instant {
        let left = self.queue.get().and_then(|queue| queue.left);
        left.unwrap_or(self.start)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use netanvil_clock::{blocking, sim::Sim};

    const MS: Duration = Duration::from_millis(1);

    /// A request with a timeout of a second that waited this long for its
    /// connection, and then this long for the reply.
    fn wait(queued: Duration, sent: Duration) -> ConnectionWait {
        let left = netanvil_clock::now() - sent;
        ConnectionWait {
            start: left - queued,
            queue: Cell::new(Some(Queue {
                limit: 1,
                since: left - queued,
                left: Some(left),
                before: Duration::ZERO,
            })),
            ..ConnectionWait::new(1000 * MS)
        }
    }

    #[test]
    fn a_request_is_only_sent_with_time_to_spare_for_the_reply() {
        let _sim = Sim::start();
        // The longest wait for a reply, and what has to be left of the timeout.
        for (longest, needed) in [
            (None, 0),
            (Some(20), 25),
            (Some(400), 500),
            (Some(720), 860),
            (Some(960), 980),
        ] {
            let target = Rc::<ReplyTimes>::default();
            if let Some(longest) = longest {
                let now = netanvil_clock::now();
                target.reply_took(longest * MS, now - longest * MS);
                target.reply_took(longest * MS, now);
            }
            let after = |queued| {
                let wait = wait(queued * MS, Duration::ZERO);
                (
                    wait.can_be_answered(&target),
                    netanvil_clock::since(wait.start),
                )
            };
            let (is_sent, waited) = after(1000 - needed - 10);
            // Unless this thread was just held up.
            assert!(is_sent || waited > (1000 - needed) * MS, "{needed}");
            assert!(!after(1000 - needed + 1).0, "{needed}");
        }
    }

    #[test]
    fn without_a_reply_the_target_decides_whether_it_is_lost() {
        let _sim = Sim::start();
        let target = Rc::<ReplyTimes>::default();
        let was_cut_short = |sent| {
            let wait = wait(100 * MS, sent * MS);
            wait.replies.replace(Some(target.clone()));
            wait.was_cut_short()
        };
        // It has not replied to anything, but may still do so.
        assert!(was_cut_short(400));
        assert!(!was_cut_short(600));
        for ago in [100, 0] {
            target.reply_took(100 * MS, netanvil_clock::now() - ago * MS);
        }
        // It has not replied to anything that was sent later.
        assert!(was_cut_short(200));
        for _ in 0..2 {
            let now = netanvil_clock::now();
            target.answered_one_sent_at(now, now);
        }
        assert!(!was_cut_short(200));
        assert!(was_cut_short(50));
    }

    /// If this thread was busy when the time was over, it notices that late.
    #[test]
    fn a_late_look_at_the_clock_gives_no_request_more_time() {
        let _sim = Sim::start();
        for (queued, is_blamed) in [(300, true), (450, false)] {
            let target = Rc::<ReplyTimes>::default();
            target.reply_took(600 * MS, netanvil_clock::now());
            // Of the timeout of 1000 ms, 700 or 550 were left.
            let wait = wait(queued * MS, 800 * MS);
            wait.had_enough_time.set(true);
            wait.replies.replace(Some(target));
            assert_eq!(!wait.was_cut_short(), is_blamed, "{queued}");
        }
    }

    /// [`ReplyTimes::has_lost`] is stricter if nothing was known.
    #[test]
    fn it_is_noted_whether_the_time_was_known_to_be_enough() {
        let _sim = Sim::start();
        type Rule = fn(&ConnectionWait, &Rc<ReplyTimes>) -> bool;
        let ends: Rule = |wait, replies| wait.ends(replies).is_ok();
        for passes in [ends, ConnectionWait::can_be_answered] {
            let replies = Rc::<ReplyTimes>::default();
            // It may have to wait more than once.
            let wait = wait(100 * MS, Duration::ZERO);
            assert!(passes(&wait, &replies));
            assert!(!wait.had_enough_time.get());
            for _ in 0..3 {
                blocking::sleep(10 * MS);
                over(&replies, 10 * MS, None);
            }
            assert!(passes(&wait, &replies));
            assert!(wait.had_enough_time.get());
            assert!(passes(&wait, &Rc::default()));
            assert!(!wait.had_enough_time.get());
        }
    }

    /// Before others that had the whole timeout could have been answered, the
    /// client may be to blame. Afterwards it is not, not even for a request that
    /// never got a connection, as the target kept all of them busy.
    #[test]
    fn a_target_that_answers_nothing_is_to_blame() {
        let _sim = Sim::start();
        for (slowest, silent, is_blamed) in [
            (0, 1100, false),
            (0, 1600, true),
            // Those that had to wait before may not have had enough time.
            (400, 1600, false),
            (400, 1900, true),
        ] {
            let target = Rc::<ReplyTimes>::default();
            if slowest > 0 {
                target.reply_took(slowest * MS, netanvil_clock::now() - silent * MS);
            }
            target.sent(netanvil_clock::now() - silent * MS);
            for left in [Some(netanvil_clock::now()), None] {
                let wait = wait(950 * MS, 10 * MS);
                let queue = wait.queue.get().unwrap();
                wait.queue.set(Some(Queue { left, ..queue }));
                wait.replies.replace(Some(target.clone()));
                assert_eq!(
                    !wait.was_cut_short(),
                    is_blamed,
                    "{slowest} {silent} {left:?}"
                );
            }
        }
    }

    /// Targets learn from requests that are over.
    fn over(replies: &Rc<ReplyTimes>, took: Duration, error: Option<ExecutionError>) {
        let wait = wait(100 * MS, took);
        wait.has_connection(replies);
        wait.is_over(error.as_ref(), netanvil_clock::now());
    }

    #[test]
    fn a_reply_is_timed_without_the_wait() {
        let _sim = Sim::start();
        let replies = Rc::<ReplyTimes>::default();
        for _ in 0..2 {
            blocking::sleep(20 * MS);
            over(&replies, 20 * MS, None);
        }
        let longest = replies.longest_wait().unwrap();
        assert_eq!(longest, 20 * MS);
        // An error that came as a reply counts, one of the connection does not.
        over(&replies, 200 * MS, Some(ExecutionError::Connect("".into())));
        assert_eq!(replies.longest_wait(), Some(longest));
        for _ in 0..2 {
            blocking::sleep(300 * MS);
            over(&replies, 300 * MS, Some(ExecutionError::Other("".into())));
        }
        assert_eq!(replies.longest_wait(), Some(300 * MS));
    }

    #[test]
    fn requests_only_leave_their_turn_after_long_waits() {
        for (queued, may_leave) in [(20, false), (300, true)] {
            let replies = Rc::<ReplyTimes>::default();
            let mut newest = 0;
            for _ in 0..200 {
                // Half of the requests get no reply.
                over(&replies, 10 * MS, None);
                over(&replies, 20 * MS, Some(ExecutionError::Timeout));
                let next = wait(queued * MS, Duration::ZERO).ends(&replies);
                newest += usize::from(next.unwrap() == Next::Newest);
            }
            assert_eq!(newest > 0, may_leave, "{newest} after {queued} ms");
        }
    }

    #[test]
    fn a_request_is_given_up_if_it_is_too_late_for_most_replies() {
        let _sim = Sim::start();
        let replies = Rc::<ReplyTimes>::default();
        let with_left = |left: u32| wait((1000 - left) * MS, Duration::ZERO).ends(&replies);
        // Nothing is known, or not enough.
        for _ in 0..3 {
            let _ = with_left(1).unwrap();
            over(&replies, 200 * MS, None);
        }
        // It takes 200 ms and a quarter of that.
        let _ = with_left(400).unwrap();
        let error = with_left(240).unwrap_err();
        assert_eq!(
            error.to_string(),
            ConnectionWait::exhausted(&wait(MS, MS)).to_string()
        );
        // The target is to blame if it does not answer at all.
        replies.sent(netanvil_clock::now() - 2000 * MS);
        assert!(with_left(200).unwrap_err().is_timeout());
    }

    #[test]
    fn a_request_that_is_late_after_a_long_wait_was_cut_short() {
        for (queued, connecting, expected) in [
            (100, 100, None),
            (100, 910, Some(false)),
            (700, 310, Some(true)),
        ] {
            let sent = wait(queued * MS, connecting * MS).may_send(Instant::now());
            let is_exhausted = sent.err().map(|e| match e {
                ExecutionError::Timeout => false,
                ExecutionError::Client(ClientError::PoolExhausted { limit: 1 }) => true,
                e => panic!("{e}"),
            });
            assert_eq!(is_exhausted, expected, "{queued} {connecting}");
        }
    }

    #[test]
    fn waits_add_up() {
        let _sim = Sim::start();
        let replies = Rc::<ReplyTimes>::default();
        let wait = wait(200 * MS, Duration::ZERO);
        assert_eq!(wait.waited(), 200 * MS);
        let _ = wait.begins(1, &replies);
        blocking::sleep(10 * MS);
        wait.left();
        assert_eq!(wait.waited(), 210 * MS);
    }
}
