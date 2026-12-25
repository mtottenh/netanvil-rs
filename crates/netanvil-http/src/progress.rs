//! What one request has done so far.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use netanvil_types::{ExecutionError, ExecutionResult, FastOpen, RequestContext, TimingBreakdown};

/// Filled in while the request runs, so that one which times out or fails
/// halfway still reports how far it got.
pub(crate) struct Progress {
    start: Instant,
    queue: Cell<Queue>,
    pub(crate) dns: Cell<Duration>,
    pub(crate) tcp: Cell<Duration>,
    pub(crate) fast_open: Cell<Option<FastOpen>>,
    pub(crate) tls: Cell<Duration>,
    sent_at: Cell<Option<Instant>>,
    head: Cell<Option<Head>>,
    /// Bytes written to the connections that this request is done with.
    bytes_sent: Cell<u64>,
    /// Bytes written to the current connection and not credited to anyone.
    written: RefCell<Option<Rc<Cell<u64>>>>,
    body_received: Cell<u64>,
    headers: RefCell<Option<Vec<(String, String)>>>,
    body: RefCell<Option<Bytes>>,
}

/// The response head.
#[derive(Clone, Copy)]
struct Head {
    status: u16,
    at: Instant,
}

/// Time spent waiting for one of a limited number of connections.
#[derive(Clone, Copy, Default)]
struct Queue {
    limit: usize,
    since: Option<Instant>,
    waited: Duration,
}

impl Queue {
    fn total(&self) -> Duration {
        self.waited + self.since.map_or(Duration::ZERO, |at| at.elapsed())
    }
}

impl Progress {
    pub(crate) fn new() -> Self {
        Self {
            start: Instant::now(),
            queue: Cell::default(),
            dns: Cell::default(),
            tcp: Cell::default(),
            fast_open: Cell::default(),
            tls: Cell::default(),
            sent_at: Cell::default(),
            head: Cell::default(),
            bytes_sent: Cell::default(),
            written: RefCell::default(),
            body_received: Cell::default(),
            headers: RefCell::default(),
            body: RefCell::default(),
        }
    }

    pub(crate) fn queued(&self, limit: usize) {
        self.queue.set(Queue {
            limit,
            since: Some(Instant::now()),
            ..self.queue.get()
        });
    }

    pub(crate) fn dequeued(&self) {
        let queue = self.queue.get();
        self.queue.set(Queue {
            since: None,
            waited: queue.total(),
            ..queue
        });
    }

    /// The request is given to an established connection, which counts what it
    /// writes in `written`.
    ///
    /// Requests that share a connection may be credited with each other's
    /// bytes, but every byte counts for exactly one of them.
    pub(crate) fn sending(&self, written: Rc<Cell<u64>>) {
        self.credit_written();
        self.written.replace(Some(written));
        self.sent_at.set(Some(Instant::now()));
    }

    fn credit_written(&self) {
        let written = self.written.borrow().as_ref().map_or(0, |w| w.take());
        self.bytes_sent.set(self.bytes_sent.get() + written);
    }

    pub(crate) fn response_head(&self, status: u16) {
        self.head.set(Some(Head {
            status,
            at: Instant::now(),
        }));
    }

    pub(crate) fn body_chunk(&self, bytes: usize) {
        self.body_received
            .set(self.body_received.get() + bytes as u64);
    }

    pub(crate) fn capture_headers(&self, headers: Vec<(String, String)>) {
        self.headers.replace(Some(headers));
    }

    pub(crate) fn capture_body(&self, body: Bytes) {
        self.body.replace(Some(body));
    }

    /// The request did not finish within `timeout`. If it spent most of that
    /// waiting for a connection of its own, the target is not to blame.
    pub(crate) fn timed_out(&self, timeout: Duration) -> ExecutionError {
        let queue = self.queue.get();
        if queue.total() > timeout / 2 {
            return crate::error::pool_exhausted(queue.limit);
        }
        ExecutionError::Timeout
    }

    pub(crate) fn into_result(
        self,
        context: &RequestContext,
        error: Option<ExecutionError>,
    ) -> ExecutionResult {
        let end = Instant::now();
        self.credit_written();
        let head = self.head.get();
        let first_byte = |head: Head| head.at - self.sent_at.get().unwrap_or(self.start);
        ExecutionResult {
            request_id: context.request_id,
            intended_time: context.intended_time,
            sent_time: context.sent_time,
            actual_time: context.actual_time,
            dispatch_time: context.dispatch_time,
            timing: TimingBreakdown {
                dns_lookup: self.dns.get(),
                tcp_connect: self.tcp.get(),
                fast_open: self.fast_open.get(),
                tls_handshake: self.tls.get(),
                time_to_first_byte: head.map_or(Duration::ZERO, first_byte),
                content_transfer: head.map_or(Duration::ZERO, |head| end - head.at),
                total: end - self.start,
            },
            status: head.map(|head| head.status),
            bytes_sent: self.bytes_sent.get(),
            response_size: self.body_received.get(),
            error,
            response_headers: self.headers.into_inner(),
            response_body: self.body.into_inner(),
        }
    }
}
