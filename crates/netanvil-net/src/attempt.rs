//! Bookkeeping for one request, from dispatch to `ExecutionResult`.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::pin::pin;
use std::time::{Duration, Instant};

use bytes::Bytes;
use netanvil_types::{ExecutionError, ExecutionResult, FastOpen, RequestContext, TimingBreakdown};

use crate::wait::ConnectionWait;
use crate::within::within_and_receive;

/// Progress of one request.
///
/// An executor creates it when the request starts, reports milestones as they
/// happen, and drives its protocol future through [`run`](Self::run). Because
/// progress is recorded as it happens, a request that times out still reports
/// what it did: bytes that were sent, and whether it was waiting for the
/// target or merely for a free connection.
pub struct Attempt {
    wait: ConnectionWait,
    tcp_connect: Cell<Duration>,
    fast_open: Cell<Option<FastOpen>>,
    write_started_at: Cell<Option<Instant>>,
    sent_at: Cell<Option<Instant>>,
    first_byte_at: Cell<Option<Instant>>,
    bytes_sent: Cell<u64>,
    bytes_received: Cell<u64>,
    last_byte_at: Cell<Option<Instant>>,
    framed_reply: Cell<Option<FramedReply>>,
    ignored: RefCell<Option<String>>,
    status: Cell<Option<u16>>,
    body: RefCell<Option<Bytes>>,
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
            wait: ConnectionWait::new(Duration::MAX),
            tcp_connect: Cell::new(Duration::ZERO),
            fast_open: Cell::new(None),
            write_started_at: Cell::new(None),
            sent_at: Cell::new(None),
            first_byte_at: Cell::new(None),
            bytes_sent: Cell::new(0),
            bytes_received: Cell::new(0),
            last_byte_at: Cell::new(None),
            framed_reply: Cell::new(None),
            ignored: RefCell::default(),
            status: Cell::new(None),
            body: RefCell::default(),
        }
    }

    /// The wait for a connection.
    pub fn wait(&self) -> &ConnectionWait {
        &self.wait
    }

    /// A connection was established in `elapsed`.
    pub fn connected(&self, elapsed: Duration) {
        self.tcp_connect.set(self.tcp_connect.get() + elapsed);
    }

    /// This was the first request of a connection that was opened with TCP Fast
    /// Open, and this is what came of it.
    pub fn fast_open(&self, outcome: Option<FastOpen>) {
        self.fast_open.set(outcome);
    }

    /// The request is written while the reply may already be arriving. If it
    /// does, there is no moment at which the request was sent and the reply had
    /// not begun, so the time to first byte is measured from here.
    pub fn write_started(&self) {
        self.write_started_at.set(Some(netanvil_clock::now()));
    }

    /// `bytes` were handed to the kernel. There may be more of the request.
    pub fn wrote(&self, bytes: u64) {
        self.bytes_sent.set(self.bytes_sent.get() + bytes);
    }

    /// The last byte of the request was handed to the kernel.
    pub fn sent(&self) {
        if self.sent_at.get().is_none() {
            self.sent_at.set(Some(netanvil_clock::now()));
        }
    }

    /// The first byte of the response arrived. Later calls have no effect.
    pub fn first_byte(&self) {
        if self.first_byte_at.get().is_none() {
            self.first_byte_at.set(Some(netanvil_clock::now()));
        }
    }

    /// `bytes` were received. Called as they arrive, so that a request that fails
    /// halfway reports what it got.
    pub fn received(&self, bytes: u64) {
        if bytes > 0 {
            self.bytes_received.set(self.bytes_received.get() + bytes);
            self.last_byte_at.set(Some(netanvil_clock::now()));
        }
    }

    /// Bytes received so far.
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
            .is_some_and(|at| netanvil_clock::since(at) >= duration)
    }

    /// Protocol-level status of the response.
    pub fn status(&self, status: u16) {
        self.status.set(Some(status));
    }

    /// The content of the complete response, for a plugin that asked for it.
    pub fn body(&self, body: impl Into<Bytes>) {
        self.body.replace(Some(body.into()));
    }

    /// Drive `request` for at most `timeout` and build the result.
    pub async fn run(
        &self,
        context: &RequestContext,
        timeout: Duration,
        request: impl Future<Output = Result<(), ExecutionError>>,
    ) -> ExecutionResult {
        self.run_and_receive(context, timeout, request, || {}).await
    }

    /// The same if another task receives the reply. When the time is over, `receive`
    /// hands over what that task has not got to yet.
    pub async fn run_and_receive(
        &self,
        context: &RequestContext,
        timeout: Duration,
        request: impl Future<Output = Result<(), ExecutionError>>,
        receive: impl FnMut(),
    ) -> ExecutionResult {
        self.wait.set_timeout(timeout);
        let error = match within_and_receive(timeout, pin!(request), receive).await {
            Some(result) => result.err(),
            None => Some(self.timed_out(timeout)),
        };
        self.finish(context, error)
    }

    /// Tell a slow target from a client that had no connection to spare.
    fn timed_out(&self, timeout: Duration) -> ExecutionError {
        if let Some(error) = self.wait.timed_out() {
            return error;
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
        let end = netanvil_clock::now();
        self.wait.is_over(error.as_ref(), end);
        let first_byte = self.first_byte_at.get();
        let ttfb = first_byte.map_or(Duration::ZERO, |at| {
            let sent = self.sent_at.get().filter(|sent| *sent <= at);
            at - sent
                .or(self.write_started_at.get())
                .unwrap_or(self.wait.start())
        });
        ExecutionResult {
            request_id: context.request_id,
            intended_time: context.intended_time,
            sent_time: context.sent_time,
            actual_time: context.actual_time,
            dispatch_time: context.dispatch_time,
            timing: TimingBreakdown {
                tcp_connect: self.tcp_connect.get(),
                fast_open: self.fast_open.get(),
                time_to_first_byte: ttfb,
                content_transfer: first_byte
                    .map_or(Duration::ZERO, |at| end.saturating_duration_since(at)),
                connection_wait: self.wait.waited(),
                total: end - self.wait.start(),
                ..Default::default()
            },
            status: self.status.get(),
            bytes_sent: self.bytes_sent.get(),
            bytes_received: self.bytes_received.get(),
            response_size: self.bytes_received.get(),
            error,
            response_headers: None,
            response_body: self.body.take(),
        }
    }
}

#[cfg(test)]
mod tests {
    use netanvil_clock::{blocking, sim};
    use std::io::Write;

    use compio::io::AsyncRead;
    use netanvil_types::ClientError;

    use super::*;

    fn context() -> RequestContext {
        let now = netanvil_clock::now();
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

    #[test]
    fn timeout_reports_what_was_sent() {
        sim::run(async {
            let a = Attempt::start();
            let r = a
                .run(&context(), Duration::from_millis(5), async {
                    a.wrote(10);
                    a.sent();
                    std::future::pending().await
                })
                .await;
            assert!(matches!(r.error, Some(ExecutionError::Timeout)));
            assert_eq!((r.request_id, r.bytes_sent), (9, 10));
            assert_eq!(r.timing.total, Duration::from_millis(5));
        });
    }

    /// It gets no processor from the time the request is sent until after its timeout.
    #[test]
    fn a_reply_in_time_counts_even_if_it_is_noticed_late() {
        sim::run(async {
            // Each time, the choice could be right by accident.
            for _ in 0..30 {
                let (socket, mut sender) = std::os::unix::net::UnixStream::pair().unwrap();
                sender.write_all(b"reply").unwrap();
                let mut socket = compio::net::UnixStream::from_std(socket).unwrap();
                let a = Attempt::start();
                let context = context();
                let mut request = pin!(a.run(&context, Duration::from_millis(5), async {
                    let received = socket.read(Vec::with_capacity(10)).await;
                    a.received(received.0.unwrap() as u64);
                    Ok(())
                }));
                assert!(futures::poll!(request.as_mut()).is_pending());
                blocking::sleep(Duration::from_millis(10));
                let r = request.await;
                assert!(r.error.is_none(), "{:?}", r.error);
                assert_eq!(r.response_size, 5);
            }
        });
    }

    #[test]
    fn timeout_after_a_short_wait_is_not_pool_exhaustion() {
        sim::run(async {
            let a = Attempt::start();
            let r = a
                .run(&context(), Duration::from_millis(400), async {
                    let _ = a.wait.begins(3, &Default::default());
                    a.wait.left();
                    std::future::pending().await // e.g. connecting
                })
                .await;
            assert!(matches!(r.error, Some(ExecutionError::Timeout)));
        });
    }

    #[test]
    fn timeout_while_queued_is_pool_exhaustion() {
        sim::run(async {
            let a = Attempt::start();
            let r = a
                .run(&context(), Duration::from_millis(5), async {
                    let _ = a.wait.begins(3, &Default::default());
                    std::future::pending().await
                })
                .await;
            assert!(matches!(
                r.error,
                Some(ExecutionError::Client(ClientError::PoolExhausted {
                    limit: 3
                }))
            ));
        });
    }

    #[test]
    fn timeout_after_a_long_wait_is_pool_exhaustion_even_if_sent() {
        sim::run(async {
            let a = Attempt::start();
            let r = a
                .run(&context(), Duration::from_millis(400), async {
                    let _ = a.wait.begins(3, &Default::default());
                    netanvil_clock::sleep(Duration::from_millis(360)).await;
                    a.wait.left();
                    a.wrote(10);
                    a.sent();
                    std::future::pending().await
                })
                .await;
            assert!(matches!(
                r.error,
                Some(ExecutionError::Client(ClientError::PoolExhausted { .. }))
            ));
        });
    }

    #[test]
    fn reply_that_never_ends_is_reported_with_what_arrived() {
        sim::run(async {
            for (timeout, progresses) in [(50, false), (1000, true)] {
                let a = Attempt::start();
                let r = a
                    .run(&context(), Duration::from_millis(timeout), async {
                        a.framed_reply(Some(64), "check the framing");
                        a.received(3);
                        // A reply that still makes progress is just slow.
                        if progresses {
                            loop {
                                netanvil_clock::sleep(Duration::from_millis(1)).await;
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
        });
    }

    #[test]
    fn first_byte_during_the_write_is_measured_from_its_start() {
        sim::run(async {
            let a = Attempt::start();
            let pause = Duration::from_millis(5);
            let r = a
                .run(&context(), Duration::from_secs(5), async {
                    netanvil_clock::sleep(pause).await; // e.g. connecting
                    a.write_started();
                    netanvil_clock::sleep(pause).await;
                    a.first_byte();
                    netanvil_clock::sleep(pause).await;
                    a.wrote(10);
                    a.sent();
                    Ok(())
                })
                .await;
            let t = r.timing;
            assert_eq!(t.time_to_first_byte, pause);
            assert_eq!(t.total, 3 * pause);
            assert!(t.time_to_first_byte + t.content_transfer + pause <= t.total);
        });
    }
}
