//! What one request has done so far.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use netanvil_net::ConnectionWait;
use netanvil_types::{ExecutionError, ExecutionResult, FastOpen, RequestContext, TimingBreakdown};

use crate::stream::Traffic;

/// Filled in while the request runs, so that one which times out or fails
/// halfway still reports how far it got.
pub(crate) struct Progress {
    /// For a connection of its own.
    pub(crate) wait: ConnectionWait,
    pub(crate) dns: Cell<Duration>,
    pub(crate) tcp: Cell<Duration>,
    pub(crate) fast_open: Cell<Option<FastOpen>>,
    pub(crate) tls: Cell<Duration>,
    sent_at: Cell<Option<Instant>>,
    head: Cell<Option<Head>>,
    /// Bytes on the connections that this request is done with.
    bytes_sent: Cell<u64>,
    bytes_received: Cell<u64>,
    /// Bytes on the current connection that are not credited to anyone.
    traffic: RefCell<Option<Rc<Traffic>>>,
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

impl Progress {
    pub(crate) fn new(timeout: Duration) -> Self {
        Self {
            wait: ConnectionWait::new(timeout),
            dns: Cell::default(),
            tcp: Cell::default(),
            fast_open: Cell::default(),
            tls: Cell::default(),
            sent_at: Cell::default(),
            head: Cell::default(),
            bytes_sent: Cell::default(),
            bytes_received: Cell::default(),
            traffic: RefCell::default(),
            body_received: Cell::default(),
            headers: RefCell::default(),
            body: RefCell::default(),
        }
    }

    /// The request is given to an established connection, which counts what it
    /// carries in `traffic`.
    ///
    /// Requests that share a connection may be credited with each other's
    /// bytes, but every byte counts for exactly one of them.
    ///
    /// Fails if the request must not be sent, because it took all of its timeout until
    /// there was a connection.
    pub(crate) fn sending(&self, traffic: Rc<Traffic>) -> Result<(), ExecutionError> {
        let now = Instant::now();
        if self.wait.is_out_of_time(now) {
            return Err(self.timed_out());
        }
        self.credit_traffic();
        self.traffic.replace(Some(traffic));
        self.sent_at.set(Some(now));
        Ok(())
    }

    fn credit_traffic(&self) {
        if let Some(traffic) = &*self.traffic.borrow() {
            let (sent, received) = (&self.bytes_sent, &self.bytes_received);
            sent.set(sent.get() + traffic.written.take());
            received.set(received.get() + traffic.read.take());
        }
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

    /// The request did not finish within its timeout. If it spent too much of
    /// that waiting for a connection of its own, the target is not to blame.
    pub(crate) fn timed_out(&self) -> ExecutionError {
        self.wait.timed_out().unwrap_or(ExecutionError::Timeout)
    }

    pub(crate) fn into_result(
        self,
        context: &RequestContext,
        error: Option<ExecutionError>,
    ) -> ExecutionResult {
        let end = Instant::now();
        self.wait.is_over(error.as_ref(), end);
        let start = self.wait.start();
        self.credit_traffic();
        let head = self.head.get();
        let first_byte = |head: Head| head.at - self.sent_at.get().unwrap_or(start);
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
                connection_wait: self.wait.waited(),
                total: end - start,
            },
            status: head.map(|head| head.status),
            bytes_sent: self.bytes_sent.get(),
            bytes_received: self.bytes_received.get(),
            response_size: self.body_received.get(),
            error,
            response_headers: self.headers.into_inner(),
            response_body: self.body.into_inner(),
        }
    }
}
