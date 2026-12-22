//! Bookkeeping for one request, from dispatch to `ExecutionResult`.

use std::cell::Cell;
use std::future::Future;
use std::time::{Duration, Instant};

use netanvil_types::{
    ClientError, ExecutionError, ExecutionResult, RequestContext, TimingBreakdown,
};

/// Progress of one request.
///
/// An executor creates it when the request starts, reports milestones as they
/// happen, and drives its protocol future through [`run`](Self::run). Because
/// progress is recorded as it happens, a request that times out still reports
/// what it did: bytes that were sent, and whether it was waiting for the
/// target or merely for a free connection.
pub struct Attempt {
    start: Instant,
    queue: Cell<Option<Queue>>,
    tcp_connect: Cell<Duration>,
    sent_at: Cell<Option<Instant>>,
    first_byte_at: Cell<Option<Instant>>,
    bytes_sent: Cell<u64>,
    bytes_received: Cell<u64>,
    status: Cell<Option<u16>>,
}

/// Wait for a connection.
#[derive(Clone, Copy)]
struct Queue {
    limit: usize,
    since: Instant,
    left: Option<Instant>,
}

impl Attempt {
    /// Start the latency clock.
    pub fn start() -> Self {
        Self {
            start: Instant::now(),
            queue: Cell::new(None),
            tcp_connect: Cell::new(Duration::ZERO),
            sent_at: Cell::new(None),
            first_byte_at: Cell::new(None),
            bytes_sent: Cell::new(0),
            bytes_received: Cell::new(0),
            status: Cell::new(None),
        }
    }

    /// The request starts waiting for one of `limit` connections.
    pub fn queued(&self, limit: usize) {
        self.queue.set(Some(Queue {
            limit,
            since: Instant::now(),
            left: None,
        }));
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

    /// A connection was established in `elapsed`.
    pub fn connected(&self, elapsed: Duration) {
        self.tcp_connect.set(self.tcp_connect.get() + elapsed);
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

    /// `bytes` of response were received.
    pub fn received(&self, bytes: u64) {
        self.bytes_received.set(self.bytes_received.get() + bytes);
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
        let error = match compio::time::timeout(timeout, request).await {
            Ok(result) => result.err(),
            Err(_elapsed) => Some(self.timed_out(timeout)),
        };
        self.finish(context, error)
    }

    /// Tell a slow target from a client that had no connection to spare. A
    /// request that got one too late to send anything counts as the latter if
    /// it spent most of its time waiting.
    fn timed_out(&self, timeout: Duration) -> ExecutionError {
        match self.queue.get() {
            Some(queue)
                if self.sent_at.get().is_none()
                    && !queue
                        .left
                        .is_some_and(|left| left - queue.since <= timeout / 2) =>
            {
                ClientError::PoolExhausted { limit: queue.limit }.into()
            }
            _ => ExecutionError::Timeout,
        }
    }

    fn finish(&self, context: &RequestContext, error: Option<ExecutionError>) -> ExecutionResult {
        let end = Instant::now();
        let first_byte = self.first_byte_at.get();
        ExecutionResult {
            request_id: context.request_id,
            intended_time: context.intended_time,
            sent_time: context.sent_time,
            actual_time: context.actual_time,
            dispatch_time: context.dispatch_time,
            timing: TimingBreakdown {
                tcp_connect: self.tcp_connect.get(),
                time_to_first_byte: first_byte.map_or(Duration::ZERO, |at| {
                    at.saturating_duration_since(self.sent_at.get().unwrap_or(self.start))
                }),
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
            .run(&context(), Duration::from_millis(50), async {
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
}
