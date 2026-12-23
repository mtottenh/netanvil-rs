//! Bookkeeping for one request, from dispatch to `ExecutionResult`.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::rc::Rc;
use std::time::{Duration, Instant};

use netanvil_types::{
    ClientError, ExecutionError, ExecutionResult, RequestContext, TimingBreakdown,
};

use crate::reclaim::Waiting;

/// Progress of one request.
///
/// An executor creates it when the request starts, reports milestones as they
/// happen, and drives its protocol future through [`run`](Self::run). Because
/// progress is recorded as it happens, a request that times out still reports
/// what it did: bytes that were sent, and whether it was waiting for the
/// target or merely for a free connection.
pub struct Attempt {
    start: Instant,
    timeout: Cell<Duration>,
    queue: Cell<Option<Queue>>,
    /// How long the target can take to reply, if known. Only of interest to a
    /// request that had to queue.
    replies: RefCell<Option<Rc<Waiting>>>,
    tcp_connect: Cell<Duration>,
    write_started_at: Cell<Option<Instant>>,
    sent_at: Cell<Option<Instant>>,
    first_byte_at: Cell<Option<Instant>>,
    bytes_sent: Cell<u64>,
    bytes_received: Cell<u64>,
    last_byte_at: Cell<Option<Instant>>,
    framed_reply: Cell<Option<FramedReply>>,
    ignored: RefCell<Option<String>>,
    status: Cell<Option<u16>>,
}

/// Wait for a connection.
#[derive(Clone, Copy)]
struct Queue {
    limit: usize,
    left: Option<Instant>,
}

/// A reply whose end is found by a rule the user chose, and may have chosen
/// wrongly.
#[derive(Clone, Copy)]
struct FramedReply {
    expected: Option<u64>,
    hint: &'static str,
}

/// A reply that made no progress for this long did not merely arrive slowly.
pub const REPLY_STALLED: Duration = Duration::from_secs(1);

impl Attempt {
    /// Start the latency clock.
    pub fn start() -> Self {
        Self {
            start: Instant::now(),
            timeout: Cell::new(Duration::MAX),
            queue: Cell::new(None),
            replies: RefCell::default(),
            tcp_connect: Cell::new(Duration::ZERO),
            write_started_at: Cell::new(None),
            sent_at: Cell::new(None),
            first_byte_at: Cell::new(None),
            bytes_sent: Cell::new(0),
            bytes_received: Cell::new(0),
            last_byte_at: Cell::new(None),
            framed_reply: Cell::new(None),
            ignored: RefCell::default(),
            status: Cell::new(None),
        }
    }

    /// The request starts waiting for one of `limit` connections.
    pub fn queued(&self, limit: usize) {
        self.queue.set(Some(Queue { limit, left: None }));
    }

    /// The wait for a connection is over.
    pub fn dequeued(&self) {
        if let Some(queue) = self.queue.get() {
            self.queue.set(Some(Queue {
                left: Some(Instant::now()),
                ..queue
            }));
        }
    }

    /// Whether the time that is left after waiting for a connection is enough
    /// for `target` to reply, judging by what it usually takes. If not, sending
    /// the request would only make the target look bad.
    ///
    /// From here on, the request compares its wait for the reply to those
    /// before it.
    pub(crate) fn can_be_answered(&self, target: &Rc<Waiting>) -> bool {
        self.replies.replace(Some(target.clone()));
        let timeout = self.timeout.get();
        let needed = target.usual_wait().map_or(timeout / 2, |usual| {
            // Some take longer than usual. But never ask for all of the timeout,
            // or nothing would be sent to a target that nearly takes that long.
            usual + (usual / 4).min(timeout.saturating_sub(usual) / 2)
        });
        self.start.elapsed() + needed <= timeout
    }

    /// Whether the client itself is to blame if no reply arrived until now: it
    /// spent so much of the timeout waiting for a connection that the target
    /// may not have had enough time for the reply.
    pub fn was_cut_short(&self) -> bool {
        let Some(queue) = self.queue.get() else {
            return false;
        };
        let Some(left) = queue.left else {
            return true;
        };
        let replies = self.replies.borrow();
        let longest = replies.as_ref().map(|target| target.longest_wait());
        let enough = longest.unwrap_or_default().max(self.timeout.get() / 2);
        left.elapsed() < enough
    }

    /// A connection was established in `elapsed`.
    pub fn connected(&self, elapsed: Duration) {
        self.tcp_connect.set(self.tcp_connect.get() + elapsed);
    }

    /// The request is written while the reply may already be arriving. If it
    /// does, there is no moment at which the request was sent and the reply had
    /// not begun, so the time to first byte is measured from here.
    pub fn write_started(&self) {
        self.write_started_at.set(Some(Instant::now()));
    }

    /// `bytes` of request were handed to the kernel.
    pub fn sent(&self, bytes: u64) {
        self.bytes_sent.set(self.bytes_sent.get() + bytes);
        if self.sent_at.get().is_none() {
            self.sent_at.set(Some(Instant::now()));
        }
    }

    /// The first byte of the response arrived. Later calls have no effect.
    pub fn first_byte(&self) {
        if self.first_byte_at.get().is_none() {
            self.first_byte_at.set(Some(Instant::now()));
        }
    }

    /// `bytes` of response were received. Called as they arrive, so that a
    /// request that fails halfway reports what it got.
    pub fn received(&self, bytes: u64) {
        if bytes > 0 {
            self.bytes_received.set(self.bytes_received.get() + bytes);
            self.last_byte_at.set(Some(Instant::now()));
        }
    }

    /// Bytes of response received so far.
    pub fn bytes_received(&self) -> u64 {
        self.bytes_received.get()
    }

    /// The end of the reply is about to be looked for. If the reply starts but
    /// never ends, the timeout is reported with what arrived and with `hint`,
    /// because the cause is probably not a slow server.
    pub fn framed_reply(&self, expected: Option<u64>, hint: &'static str) {
        self.framed_reply.set(Some(FramedReply { expected, hint }));
    }

    /// Something arrived that is not the response. The request goes on waiting,
    /// but if it times out, the error says `why` this was not accepted.
    pub fn ignored(&self, why: String) {
        self.ignored.replace(Some(why));
    }

    /// Whether part of the reply arrived, but nothing in the last `duration`.
    pub fn stalled_for(&self, duration: Duration) -> bool {
        self.last_byte_at
            .get()
            .is_some_and(|at| at.elapsed() >= duration)
    }

    /// Protocol-level status of the response.
    pub fn status(&self, status: u16) {
        self.status.set(Some(status));
    }

    /// Drive `request` for at most `timeout` and build the result.
    pub async fn run(
        &self,
        context: &RequestContext,
        timeout: Duration,
        request: impl Future<Output = Result<(), ExecutionError>>,
    ) -> ExecutionResult {
        self.timeout.set(timeout);
        let error = match compio::time::timeout(timeout, request).await {
            Ok(result) => result.err(),
            Err(_elapsed) => Some(self.timed_out(timeout)),
        };
        self.finish(context, error)
    }

    /// Tell a slow target from a client that had no connection to spare.
    fn timed_out(&self, timeout: Duration) -> ExecutionError {
        if let Some(queue) = self.queue.get().filter(|_| self.was_cut_short()) {
            return ClientError::PoolExhausted { limit: queue.limit }.into();
        }
        if let Some(why) = self.ignored.take() {
            return ExecutionError::TimedOut(format!("not accepted: {why}"));
        }
        match self.framed_reply.get() {
            Some(reply) if self.stalled_for(REPLY_STALLED.min(timeout / 2)) => {
                let received = self.bytes_received.get();
                let of = reply.expected.map_or(String::new(), |n| format!(" of {n}"));
                ExecutionError::TimedOut(format!(
                    "incomplete reply, {received}{of} bytes: {}",
                    reply.hint
                ))
            }
            _ => ExecutionError::Timeout,
        }
    }

    fn finish(&self, context: &RequestContext, error: Option<ExecutionError>) -> ExecutionResult {
        let end = Instant::now();
        let first_byte = self.first_byte_at.get();
        let ttfb = first_byte.map_or(Duration::ZERO, |at| {
            let sent = self.sent_at.get().filter(|sent| *sent <= at);
            at - sent.or(self.write_started_at.get()).unwrap_or(self.start)
        });
        ExecutionResult {
            request_id: context.request_id,
            intended_time: context.intended_time,
            sent_time: context.sent_time,
            actual_time: context.actual_time,
            dispatch_time: context.dispatch_time,
            timing: TimingBreakdown {
                tcp_connect: self.tcp_connect.get(),
                time_to_first_byte: ttfb,
                content_transfer: first_byte
                    .map_or(Duration::ZERO, |at| end.saturating_duration_since(at)),
                total: end - self.start,
                ..Default::default()
            },
            status: self.status.get(),
            bytes_sent: self.bytes_sent.get(),
            response_size: self.bytes_received.get(),
            error,
            response_headers: None,
            response_body: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context() -> RequestContext {
        let now = Instant::now();
        RequestContext {
            request_id: 9,
            intended_time: now,
            sent_time: now,
            actual_time: now,
            dispatch_time: now,
            core_id: 0,
            is_sampled: false,
            session_id: None,
        }
    }

    #[compio::test]
    async fn timeout_reports_what_was_sent() {
        let a = Attempt::start();
        let r = a
            .run(&context(), Duration::from_millis(5), async {
                a.sent(10);
                std::future::pending().await
            })
            .await;
        assert!(matches!(r.error, Some(ExecutionError::Timeout)));
        assert_eq!((r.request_id, r.bytes_sent), (9, 10));
        assert!(r.timing.total >= Duration::from_millis(5));
    }

    #[compio::test]
    async fn timeout_after_a_short_wait_is_not_pool_exhaustion() {
        let a = Attempt::start();
        let r = a
            .run(&context(), Duration::from_millis(400), async {
                a.queued(3);
                a.dequeued();
                std::future::pending().await // e.g. connecting
            })
            .await;
        assert!(matches!(r.error, Some(ExecutionError::Timeout)));
    }

    #[compio::test]
    async fn timeout_while_queued_is_pool_exhaustion() {
        let a = Attempt::start();
        let r = a
            .run(&context(), Duration::from_millis(5), async {
                a.queued(3);
                std::future::pending().await
            })
            .await;
        assert!(matches!(
            r.error,
            Some(ExecutionError::Client(ClientError::PoolExhausted {
                limit: 3
            }))
        ));
    }

    #[compio::test]
    async fn timeout_after_a_long_wait_is_pool_exhaustion_even_if_sent() {
        let a = Attempt::start();
        let r = a
            .run(&context(), Duration::from_millis(400), async {
                a.queued(3);
                compio::time::sleep(Duration::from_millis(360)).await;
                a.dequeued();
                a.sent(10);
                std::future::pending().await
            })
            .await;
        assert!(matches!(
            r.error,
            Some(ExecutionError::Client(ClientError::PoolExhausted { .. }))
        ));
    }

    #[compio::test]
    async fn reply_that_never_ends_is_reported_with_what_arrived() {
        for (timeout, progresses) in [(50, false), (1000, true)] {
            let a = Attempt::start();
            let r = a
                .run(&context(), Duration::from_millis(timeout), async {
                    a.framed_reply(Some(64), "check the framing");
                    a.received(3);
                    // A reply that still makes progress is just slow.
                    if progresses {
                        loop {
                            compio::time::sleep(Duration::from_millis(1)).await;
                            a.received(1);
                        }
                    }
                    std::future::pending().await
                })
                .await;
            match r.error {
                Some(ExecutionError::TimedOut(m)) if !progresses => {
                    assert!(m.ends_with("3 of 64 bytes: check the framing"), "{m}")
                }
                Some(ExecutionError::Timeout) if progresses => {}
                other => panic!("{other:?}"),
            }
            assert!(r.response_size >= 3);
        }
    }

    #[compio::test]
    async fn first_byte_during_the_write_is_measured_from_its_start() {
        let a = Attempt::start();
        let pause = Duration::from_millis(5);
        let r = a
            .run(&context(), Duration::from_secs(5), async {
                compio::time::sleep(pause).await; // e.g. connecting
                a.write_started();
                compio::time::sleep(pause).await;
                a.first_byte();
                compio::time::sleep(pause).await;
                a.sent(10);
                Ok(())
            })
            .await;
        let t = r.timing;
        assert!(t.time_to_first_byte >= pause);
        assert!(t.time_to_first_byte + t.content_transfer + pause <= t.total);
    }
}
