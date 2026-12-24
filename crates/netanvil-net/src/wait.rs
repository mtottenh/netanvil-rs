//! The wait of one request for a connection, and whether it leaves enough time
//! for the reply.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use netanvil_types::{ClientError, ExecutionError};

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
/// 4. [`is_over`](Self::is_over) once the request has succeeded or failed.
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
            start: Instant::now(),
            timeout: Cell::new(timeout),
            queue: Cell::new(None),
            replies: RefCell::default(),
            has_connection: Cell::new(false),
        }
    }

    /// When the request started.
    pub fn start(&self) -> Instant {
        self.start
    }

    pub(crate) fn timeout(&self) -> Duration {
        self.timeout.get()
    }

    pub(crate) fn set_timeout(&self, timeout: Duration) {
        self.timeout.set(timeout);
    }

    /// All `limit` connections to the target are taken, so the request waits.
    /// [`Next::Newest`] applies to the queue with this request.
    pub fn begins(&self, limit: usize, replies: &ReplyTimes) -> Next {
        let now = Instant::now();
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
    /// Fails if the time that is left is not enough for a reply. The request
    /// must not be sent then. It would keep the connection from requests that
    /// can still be answered, and cost the connection when it times out.
    ///
    /// Before the first reply, half of the timeout has to be left. But if the
    /// request is `alone`, with no other to this target in the queue, it is sent
    /// in any case then: nobody gains if it gives up, and it may be the first to
    /// get a reply.
    pub fn ends(&self, replies: &Rc<ReplyTimes>, alone: bool) -> Result<Next, ExecutionError> {
        self.left();
        let may_try = alone && replies.longest_wait().is_none();
        if !may_try && !self.can_be_answered(replies) {
            return Err(self.exhausted());
        }
        // As long as nobody waits for long, each request has enough time to
        // find out that replies take longer, and all can keep their turn.
        let timeout = self.timeout.get();
        let has_waited_long = self.start.elapsed() > timeout / 8;
        Ok((has_waited_long && replies.selects_sample(timeout, Instant::now())).into())
    }

    /// The wait is over.
    pub(crate) fn left(&self) {
        if let Some(queue) = self.queue.get() {
            self.queue.set(Some(Queue {
                left: Some(Instant::now()),
                ..queue
            }));
        }
    }

    /// Whether the time that is left is enough for the target to reply, judging
    /// by its latest replies. If not, sending the request would only make the
    /// target look bad.
    pub(crate) fn can_be_answered(&self, replies: &Rc<ReplyTimes>) -> bool {
        self.replies.replace(Some(replies.clone()));
        let timeout = self.timeout.get();
        self.start.elapsed() + replies.time_to_reply(timeout) <= timeout
    }

    /// The request uses a connection from now on, or opens one. Others can
    /// expect to need as long as it does from here.
    pub fn has_connection(&self, replies: &Rc<ReplyTimes>) {
        replies.sent(self.served_at());
        self.replies.replace(Some(replies.clone()));
        self.has_connection.set(true);
    }

    /// The request ended `now`, with an error or without.
    pub fn is_over(&self, error: Option<&ExecutionError>, now: Instant) {
        if !self.has_connection.replace(false) {
            return;
        }
        let replies = self.replies.borrow();
        let Some(replies) = &*replies else { return };
        match error {
            // The latter is an error that the target replied with.
            None | Some(ExecutionError::Other(_)) => replies.answered(self.served_at(), now),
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
            queue.before + (queue.left.unwrap_or_else(Instant::now) - queue.since)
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
        let Some(sent) = queue.left else {
            return true;
        };
        let timeout = self.timeout.get();
        match &*self.replies.borrow() {
            Some(replies) if replies.longest_wait().is_some() => {
                !replies.has_lost(sent, timeout, Instant::now())
            }
            // As much as a request needs to be sent. One that was alone may have
            // had less, and then its timeout says nothing.
            _ => sent.elapsed() < timeout / 2,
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

    const MS: Duration = Duration::from_millis(1);

    /// A request with a timeout of a second that waited this long for its
    /// connection, and then this long for the reply.
    fn wait(queued: Duration, sent: Duration) -> ConnectionWait {
        let left = Instant::now() - sent;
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
        // The longest wait for a reply, and what has to be left of the timeout.
        for (longest, needed) in [
            (None, 500),
            (Some(20), 25),
            (Some(400), 500),
            (Some(720), 860),
            (Some(960), 980),
        ] {
            let target = Rc::<ReplyTimes>::default();
            if let Some(longest) = longest {
                target.reply_took(longest * MS, Instant::now());
            }
            let after = |queued| {
                let wait = wait(queued * MS, Duration::ZERO);
                (wait.can_be_answered(&target), wait.start.elapsed())
            };
            let (is_sent, waited) = after(1000 - needed - 10);
            // Unless this thread was just held up.
            assert!(is_sent || waited > (1000 - needed) * MS, "{needed}");
            assert!(!after(1000 - needed + 1).0, "{needed}");
        }
    }

    #[test]
    fn without_a_reply_the_target_decides_whether_it_is_lost() {
        let target = Rc::<ReplyTimes>::default();
        let was_cut_short = |sent| {
            let wait = wait(100 * MS, sent * MS);
            wait.replies.replace(Some(target.clone()));
            wait.was_cut_short()
        };
        // It has not replied to anything, but may still do so.
        assert!(was_cut_short(400));
        assert!(!was_cut_short(600));
        target.reply_took(100 * MS, Instant::now());
        // It has not replied to anything that was sent later.
        assert!(was_cut_short(200));
        for _ in 0..2 {
            let now = Instant::now();
            target.answered_one_sent_at(now, now);
        }
        assert!(!was_cut_short(200));
        assert!(was_cut_short(50));
    }

    #[test]
    fn a_silent_target_is_not_blamed_for_a_request_without_time() {
        let target = Rc::<ReplyTimes>::default();
        target.sent(Instant::now() - 5000 * MS);
        for (sent, is_blamed) in [(100, false), (600, true)] {
            let wait = wait(900 * MS, sent * MS);
            wait.replies.replace(Some(target.clone()));
            assert_eq!(!wait.was_cut_short(), is_blamed, "{sent}");
        }
    }

    /// Targets learn from requests that are over.
    fn over(replies: &Rc<ReplyTimes>, took: Duration, error: Option<ExecutionError>) {
        let wait = wait(100 * MS, took);
        wait.has_connection(replies);
        wait.is_over(error.as_ref(), Instant::now());
    }

    #[test]
    fn a_reply_is_timed_without_the_wait() {
        let replies = Rc::<ReplyTimes>::default();
        over(&replies, 20 * MS, None);
        let longest = replies.longest_wait().unwrap();
        assert!((20 * MS..90 * MS).contains(&longest), "{longest:?}");
        // An error that came as a reply counts, one of the connection does not.
        over(&replies, 200 * MS, Some(ExecutionError::Connect("".into())));
        assert_eq!(replies.longest_wait(), Some(longest));
        for _ in 0..2 {
            over(&replies, 300 * MS, Some(ExecutionError::Other("".into())));
        }
        assert!(replies.longest_wait().unwrap() >= 300 * MS);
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
                let next = wait(queued * MS, Duration::ZERO).ends(&replies, false);
                newest += usize::from(next.unwrap() == Next::Newest);
            }
            assert_eq!(newest > 0, may_leave, "{newest} after {queued} ms");
        }
    }

    #[test]
    fn without_a_reply_a_request_is_sent_late_only_if_no_other_waits() {
        let replies = Rc::<ReplyTimes>::default();
        let late = || wait(900 * MS, Duration::ZERO);
        assert!(late().ends(&replies, true).is_ok());
        assert_eq!(
            late().ends(&replies, false).unwrap_err().to_string(),
            late().exhausted().to_string()
        );
        over(&replies, 200 * MS, None);
        assert!(late().ends(&replies, true).is_err());
    }

    #[test]
    fn waits_add_up() {
        let replies = Rc::<ReplyTimes>::default();
        let wait = wait(200 * MS, Duration::ZERO);
        assert_eq!(wait.waited(), 200 * MS);
        let _ = wait.begins(1, &replies);
        std::thread::sleep(10 * MS);
        wait.left();
        assert!(wait.waited() >= 210 * MS);
    }
}
