use std::rc::Rc;
use std::time::{Duration, Instant};

use bytes::Bytes;

// ---------------------------------------------------------------------------
// Protocol-generic spec bound
// ---------------------------------------------------------------------------

/// Marker trait for protocol-specific request specifications.
///
/// Every protocol (HTTP, gRPC, raw TCP, etc.) defines its own spec type
/// that implements this trait. The pipeline traits (`RequestGenerator`,
/// `RequestTransformer`, `RequestExecutor`) are generic over any
/// `ProtocolSpec` via an associated type.
pub trait ProtocolSpec: std::fmt::Debug + Clone + 'static {}

impl ProtocolSpec for HttpRequestSpec {}

/// Context for a single request, created by the worker scheduling loop.
#[derive(Debug, Clone)]
pub struct RequestContext {
    /// Unique among the requests of one test on one node. The workers take
    /// turns (`sequence * workers + core_id`), so use `core_id` to tell them
    /// apart rather than deriving it from this.
    pub request_id: u64,
    /// When this request SHOULD have been sent (for coordinated omission tracking)
    pub intended_time: Instant,
    /// When the timer thread handed the request to the I/O worker, normally
    /// before `intended_time`.
    pub sent_time: Instant,
    /// When the I/O worker started on the request, never before `intended_time`.
    pub actual_time: Instant,
    /// When the request task started executing. Everything before this point is
    /// client-side delay. During `generate` and `transform`, which run earlier,
    /// this equals `actual_time`.
    pub dispatch_time: Instant,
    /// Which core is executing this request
    pub core_id: usize,
    /// Whether this request is selected for detailed sampling
    pub is_sampled: bool,
    /// Session ID, if session simulation is active
    pub session_id: Option<u64>,
}

/// What to send. Produced by RequestGenerator, modified by RequestTransformer.
/// HTTP-specific: carries method, URL, headers, and optional body.
#[derive(Debug, Clone, Default)]
pub struct HttpRequestSpec {
    pub method: http::Method,
    pub url: String,
    /// Headers of this request alone. See [`all_headers`](Self::all_headers).
    pub headers: Vec<(String, String)>,
    /// Headers that many requests have in common, sent after `headers`. They
    /// are parsed once instead of for every request. The configured headers are
    /// here, so anything that needs to know all headers must look at both.
    pub shared_headers: Option<Rc<http::HeaderMap>>,
    /// Requests with the same body share it.
    pub body: Option<Bytes>,
}

impl HttpRequestSpec {
    /// Names and values of `headers`, then of `shared_headers`. Of a name that
    /// is there more than once, the client sends all values where the first is.
    pub fn all_headers(&self) -> impl Iterator<Item = (&str, &[u8])> {
        let own = self.headers.iter();
        let shared = self
            .shared_headers
            .iter()
            .flat_map(|headers| headers.iter());
        own.map(|(name, value)| (name.as_str(), value.as_bytes()))
            .chain(shared.map(|(name, value)| (name.as_str(), value.as_bytes())))
    }
}

/// What happened. Produced by RequestExecutor, consumed by MetricsCollector.
#[derive(Debug, Clone)]
pub struct ExecutionResult {
    pub request_id: u64,
    pub intended_time: Instant,
    pub sent_time: Instant,
    pub actual_time: Instant,
    pub dispatch_time: Instant,
    pub timing: TimingBreakdown,
    /// The target's own verdict in terms of its protocol: an HTTP status, a DNS
    /// response code, 0 to 2 for Redis (success, null, error). None for TCP and
    /// UDP, which have no such thing. Only for scripts and the event log;
    /// everything else uses the [`outcome`](Self::outcome).
    pub status: Option<u16>,
    /// Bytes sent to the target, also if the request failed. Includes what the
    /// protocol adds to the payload.
    pub bytes_sent: u64,
    /// Bytes received from the target, counted like those sent: also if the
    /// request failed, and with what the protocol adds to the payload.
    pub bytes_received: u64,
    /// The size of the response as scripts and the event log see it. For HTTP,
    /// what has arrived of its body; otherwise the same as `bytes_received`.
    pub response_size: u64,
    pub error: Option<ExecutionError>,
    /// Response headers, populated when capture_headers is enabled on the executor.
    /// Each entry is (header_name, header_value). The values of a header that came
    /// several times follow each other, in their order.
    pub response_headers: Option<Vec<(String, String)>>,
    /// Content of the response, if the executor was told to keep it and a complete
    /// one arrived. The body for HTTP; the message without framing for TCP, and
    /// without our sequence number for UDP; the DNS message; the reply as it is on
    /// the wire for Redis. Never only a part of it.
    /// Uses `bytes::Bytes` for zero-copy sharing (reference-counted, no memcpy).
    pub response_body: Option<Bytes>,
}

/// Latency breakdown for a single request.
#[derive(Debug, Clone, Default)]
pub struct TimingBreakdown {
    pub dns_lookup: Duration,
    pub tcp_connect: Duration,
    /// Set for the first answered request of a connection that was opened with
    /// TCP Fast Open. If data left with the SYN, nothing waited for the TCP
    /// handshake: `tcp_connect` is next to nothing, and the round trip is part
    /// of `tls_handshake`, or else of `time_to_first_byte`.
    pub fast_open: Option<FastOpen>,
    pub tls_handshake: Duration,
    pub time_to_first_byte: Duration,
    pub content_transfer: Duration,
    /// How long the request waited because all connections or sockets that it
    /// could have used were taken. 0 if it got or opened one at once.
    pub connection_wait: Duration,
    /// From the start of execution to completion, with the wait for a
    /// connection.
    pub total: Duration,
}

impl TimingBreakdown {
    /// What the target took, including DNS lookup, connect and TLS handshake:
    /// everything but the wait for a connection.
    pub fn service_time(&self) -> Duration {
        self.total.saturating_sub(self.connection_wait)
    }
}

/// What became of the attempt to send data along with the SYN of a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FastOpen {
    /// The server took the data, which saved a round trip.
    Accepted,
    /// The SYN had no data, because the kernel has no cookie of this server yet.
    /// It asks for one, for later connections. A server without Fast Open never
    /// sends any. If the kernel has stopped using Fast Open for a while
    /// (`tcp_fastopen_blackhole_timeout_sec`), it looks the same.
    NoCookie,
    /// The server ignored the data, so it was sent again after the handshake.
    /// The server no longer accepts the cookie, or has too many such
    /// connections waiting.
    Ignored,
    /// The SYN had to be sent again, without data. If this happens often,
    /// something on the way drops SYNs that have some.
    Lost,
}

/// Errors that can occur during request execution.
#[derive(Debug, Clone, thiserror::Error)]
pub enum ExecutionError {
    #[error("connection failed: {0}")]
    Connect(String),

    #[error("request timed out")]
    Timeout,

    /// The request timed out, and there is a likelier cause than a slow
    /// target, for instance a reply whose end was never recognised.
    #[error("request timed out: {0}")]
    TimedOut(String),

    #[error("HTTP error: {0}")]
    Http(String),

    #[error("TLS error: {0}")]
    Tls(String),

    #[error("protocol error: {0}")]
    Protocol(String),

    /// The load generator itself could not issue the request. Says nothing
    /// about the target.
    #[error("client-side failure: {0}")]
    Client(#[from] ClientError),

    /// Anything else. If the result has a status, this is what the target
    /// answered.
    #[error("{0}")]
    Other(String),
}

impl ExecutionError {
    /// Whether the request ran into its time limit, whatever is known about the
    /// cause.
    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Timeout | Self::TimedOut(_))
    }
}

/// Reasons the load generator could not issue a request.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ClientError {
    /// The request timed out while every connection the pool may open was busy,
    /// or shortly after it finally got one. Or it was not sent when it got one,
    /// because the time that was left was probably not enough for a reply.
    #[error("connection pool exhausted (all {limit} in use)")]
    PoolExhausted { limit: usize },

    /// The request was sent, but had to make room for another before the reply
    /// arrived. The reply may well have been on its way.
    #[error("too many requests waiting, gave up on the reply after {after:.1?}")]
    GaveUp { after: Duration },

    /// No free local port (or local address) for a new connection.
    #[error("local ports exhausted: {0}")]
    PortsExhausted(String),

    /// The process or system file descriptor limit was reached.
    #[error("file descriptors exhausted: {0}")]
    FdsExhausted(String),

    /// The request cannot be expressed in the selected protocol.
    #[error("invalid request: {0}")]
    InvalidRequest(String),

    /// The code that executes requests panicked.
    #[error("request task panicked: {0}")]
    Panicked(String),
}

/// What became of a request, in the same terms for every protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The target answered as it should. The only outcome with a latency.
    Success,
    /// The target answered with an error.
    Rejected,
    /// There was no usable connection to the target, for example because it
    /// refused or the TLS handshake failed.
    NotConnected,
    /// There was no complete answer in time.
    TimedOut,
    /// The exchange failed, for example because the connection was reset.
    Broken,
    /// The load generator had too few connections or sockets, so the request
    /// waited in vain for one, or could not wait for its answer any longer.
    GaveUp,
    /// The load generator could not issue the request.
    NotIssued,
}

/// What is known about the latency of a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LatencyEvidence {
    /// It was answered, after the time that was measured.
    Measured,
    /// It waited, or was sent, and there was no answer. Whatever its latency
    /// would have been, it is longer than those that were measured.
    Unbounded,
    /// The target turned it down. That says nothing about how long the others
    /// take, unless there are no others.
    TurnedDown,
    /// The target was not involved.
    None,
}

impl Outcome {
    /// Every outcome has to be listed: one that is missing would make a target
    /// look fast that is not.
    pub fn latency_evidence(self) -> LatencyEvidence {
        match self {
            Self::Success => LatencyEvidence::Measured,
            Self::TimedOut | Self::Broken | Self::GaveUp => LatencyEvidence::Unbounded,
            Self::Rejected | Self::NotConnected => LatencyEvidence::TurnedDown,
            Self::NotIssued => LatencyEvidence::None,
        }
    }
}

/// Who is to blame that a request did not start when it was due. None of the
/// parts hides anything: together, they are the time from when it was due until
/// it started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Delays {
    /// Handed to the worker after it was due.
    pub timer: Duration,
    /// Due and handed out, but the worker was asleep or busy.
    pub worker: Duration,
    /// From then until the request task ran: generator, transformer, and other
    /// tasks of the worker.
    pub task: Duration,
}

impl ExecutionResult {
    /// The parts of the delay before the start of execution. Waiting for the due
    /// time is not part of it.
    pub fn delays(&self) -> Delays {
        let ready = self.sent_time.max(self.intended_time);
        Delays {
            timer: ready - self.intended_time,
            worker: self.actual_time.saturating_duration_since(ready),
            task: self
                .dispatch_time
                .saturating_duration_since(self.actual_time.max(ready)),
        }
    }

    /// How long before it was due the request was handed to the worker.
    pub fn handout_lead(&self) -> Duration {
        self.intended_time.saturating_duration_since(self.sent_time)
    }

    /// Classify the result. A `status` of at least `error_threshold` is
    /// an error, unless the threshold is 0.
    pub fn outcome(&self, error_threshold: u16) -> Outcome {
        match &self.error {
            None => match self.status {
                Some(s) if error_threshold > 0 && s >= error_threshold => Outcome::Rejected,
                _ => Outcome::Success,
            },
            Some(ExecutionError::Connect(_) | ExecutionError::Tls(_)) => Outcome::NotConnected,
            Some(ExecutionError::Timeout | ExecutionError::TimedOut(_)) => Outcome::TimedOut,
            Some(ExecutionError::Client(error)) => match error {
                ClientError::PoolExhausted { .. } | ClientError::GaveUp { .. } => Outcome::GaveUp,
                ClientError::PortsExhausted(_)
                | ClientError::FdsExhausted(_)
                | ClientError::InvalidRequest(_)
                | ClientError::Panicked(_) => Outcome::NotIssued,
            },
            Some(ExecutionError::Other(_)) if self.status.is_some() => Outcome::Rejected,
            Some(
                ExecutionError::Http(_) | ExecutionError::Protocol(_) | ExecutionError::Other(_),
            ) => Outcome::Broken,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(status: Option<u16>, error: Option<ExecutionError>) -> ExecutionResult {
        let now = Instant::now();
        ExecutionResult {
            request_id: 0,
            intended_time: now,
            sent_time: now,
            actual_time: now,
            dispatch_time: now,
            timing: TimingBreakdown::default(),
            status,
            bytes_sent: 0,
            bytes_received: 0,
            response_size: 0,
            error,
            response_headers: None,
            response_body: None,
        }
    }

    fn outcome(status: Option<u16>, error: Option<ExecutionError>, threshold: u16) -> Outcome {
        result(status, error).outcome(threshold)
    }

    #[test]
    fn the_parts_of_the_delay_add_up_to_the_whole() {
        let start = Instant::now();
        let at = |us| start + Duration::from_micros(us);
        let us = Duration::from_micros;
        // Due, handed out, taken, started; then the lead and the three parts.
        for ([due, sent, taken, started], lead, parts) in [
            // Waiting for the due time is not a delay.
            ([1000, 0, 1000, 1000], 1000, [0, 0, 0]),
            ([1000, 100, 1020, 1023], 900, [0, 20, 3]),
            // The timer was behind, and the worker only had to do with the rest.
            ([1000, 1500, 1520, 1523], 0, [500, 20, 3]),
        ] {
            let result = ExecutionResult {
                intended_time: at(due),
                sent_time: at(sent),
                actual_time: at(taken),
                dispatch_time: at(started),
                ..result(None, None)
            };
            let delays = result.delays();
            assert_eq!([delays.timer, delays.worker, delays.task], parts.map(us));
            assert_eq!(
                delays.timer + delays.worker + delays.task,
                us(started - due)
            );
            assert_eq!(result.handout_lead(), us(lead));
        }
    }

    #[test]
    fn outcomes_mean_the_same_for_every_protocol() {
        assert_eq!(outcome(Some(200), None, 400), Outcome::Success);
        assert_eq!(outcome(Some(400), None, 400), Outcome::Rejected);
        assert_eq!(outcome(Some(500), None, 0), Outcome::Success);
        // An HTTP response that breaks off is not an answer.
        let reset = ExecutionError::Http("reset".into());
        assert_eq!(outcome(Some(200), Some(reset), 400), Outcome::Broken);

        // A Redis or DNS error has a code below any threshold.
        let answer = ExecutionError::Other("ERR unknown command".into());
        assert_eq!(outcome(Some(2), Some(answer.clone()), 0), Outcome::Rejected);
        assert_eq!(outcome(None, Some(answer), 0), Outcome::Broken);

        for (error, expected) in [
            (
                ExecutionError::Connect("refused".into()),
                Outcome::NotConnected,
            ),
            (ExecutionError::Timeout, Outcome::TimedOut),
            (ExecutionError::TimedOut("why".into()), Outcome::TimedOut),
            (
                ClientError::PoolExhausted { limit: 1 }.into(),
                Outcome::GaveUp,
            ),
            (
                ClientError::GaveUp {
                    after: Duration::from_secs(1),
                }
                .into(),
                Outcome::GaveUp,
            ),
            (
                ClientError::InvalidRequest("no host".into()).into(),
                Outcome::NotIssued,
            ),
            (
                ClientError::PortsExhausted("none".into()).into(),
                Outcome::NotIssued,
            ),
            (ExecutionError::Tls("bad".into()), Outcome::NotConnected),
            (ExecutionError::Protocol("bad".into()), Outcome::Broken),
        ] {
            assert_eq!(outcome(None, Some(error), 400), expected);
        }
    }
}
