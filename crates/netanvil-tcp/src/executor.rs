//! TCP request executor implementing [`RequestExecutor`].

use std::cell::Cell;
use std::collections::HashSet;
use std::future::Future;
use std::io;
use std::pin::pin;
use std::sync::Once;
use std::time::Duration;

use compio::buf::BufResult;
use netanvil_net::{
    classify_connect, classify_fast_open, classify_io, connect, fast_open_outcome, invalid_request,
    Attempt, BufferCache, Checkout, ConnectOptions, Lease, Message, Metered, Pool, PoolConfig,
    ReusePolicy, StreamReader, REPLY_STALLED,
};
use netanvil_types::target::Targets;
use netanvil_types::{
    ConnectionPolicy, ConnectionUse, ExecutionError, ExecutionResult, Protocol, RequestContext,
    RequestExecutor,
};

use crate::conn::{Agreement, Drain, Inbound, RrSizes, TcpConn};
use crate::framing::{self, mismatch_hint, Searched};
use crate::protocol;
use crate::spec::{TcpFraming, TcpRequestSpec, TcpTestMode};

/// Echo payloads up to this size are written completely before reading the
/// reply. An echo server may block on sending the first part of a larger one
/// back while the client is still writing the rest, so those are written and
/// read at the same time.
const SEQUENTIAL_ECHO_LIMIT: usize = 32 * 1024;

/// Initial capacity of the buffers requests are assembled in.
const WRITE_BUFFER: usize = 4 * 1024;

/// Configuration of a [`TcpExecutor`].
#[derive(Debug, Clone)]
pub struct TcpConfig {
    /// Limit for a whole request, including the wait for a free connection.
    pub request_timeout: Duration,
    /// Connections open at once per core and target. 0 = unlimited.
    pub max_connections: usize,
    /// Connections open at once per core over all targets. 0 = unlimited.
    pub max_total_connections: usize,
    /// Close connections that were idle for longer than this.
    pub idle_timeout: Option<Duration>,
    pub policy: ConnectionPolicy,
    pub connect: ConnectOptions,
    /// Put the content of responses into the results. Costs a copy of each.
    pub keep_response_bodies: bool,
}

impl Default for TcpConfig {
    fn default() -> Self {
        Self {
            request_timeout: Protocol::Tcp.facts().default_request_timeout,
            max_connections: 0,
            max_total_connections: 0,
            idle_timeout: None,
            policy: ConnectionPolicy::KeepAlive,
            connect: ConnectOptions::default(),
            keep_response_bodies: false,
        }
    }
}

/// TCP executor with connection pooling and multi-mode support.
///
/// Each I/O worker core owns one instance, `Rc`-shared between the request
/// tasks of that core.
///
/// # Requests beyond the connection limit
///
/// The limit applies to each target separately, so that one that stalls does not
/// take connections away from the others. A second limit, for all targets
/// together, bounds the file descriptors of tests with many targets; within it,
/// [`Pool`] keeps targets that stall from shutting out the others. A request that finds every connection
/// to its target busy waits for one, and the wait is
/// part of its latency: in an open-loop test it is delay a real client with
/// this many connections would see. The request timeout bounds the wait; a
/// request that got no connection, or got it too late for a reply, fails with
/// [`ClientError::PoolExhausted`](netanvil_types::ClientError), not as a
/// timeout of the target. See [`netanvil_net::ConnectionWait`].
///
/// # Reused connections
///
/// A connection is reused only after its reply was consumed exactly, and only
/// if the server neither closed it nor sent anything since. This is checked
/// right before the next request is written; surplus data that arrives between
/// that check and the reply cannot be told from the reply. It makes one request
/// look too fast, and the bytes left over then fail that request or the next.
///
/// A request whose
/// connection is closed before the reply arrives fails; it is not retried,
/// because the server may have acted on it.
pub struct TcpExecutor {
    request_timeout: Duration,
    connect: ConnectOptions,
    keep_response_bodies: bool,
    reuse: ReusePolicy,
    pool: Pool<Agreement, TcpConn>,
    /// Sizes seen in RR mode so far; `None` before the first request.
    rr_sizes: Cell<Option<RrSizes>>,
    write_buffers: BufferCache,
    searched: Searched,
}

impl Default for TcpExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl TcpExecutor {
    pub fn new() -> Self {
        Self::with_config(TcpConfig::default())
    }

    pub fn with_timeout(timeout: Duration) -> Self {
        Self::with_config(TcpConfig {
            request_timeout: timeout,
            ..Default::default()
        })
    }

    /// # Panics
    /// If the policy's `connection_lifetime` has invalid parameters;
    /// `TestConfig::validate` rejects those.
    pub fn with_pool(timeout: Duration, max_connections: usize, policy: ConnectionPolicy) -> Self {
        Self::with_config(TcpConfig {
            request_timeout: timeout,
            max_connections,
            policy,
            ..Default::default()
        })
    }

    pub fn with_config(config: TcpConfig) -> Self {
        Self {
            request_timeout: config.request_timeout,
            connect: config.connect,
            keep_response_bodies: config.keep_response_bodies,
            reuse: ReusePolicy::new(config.policy),
            pool: Pool::new(PoolConfig {
                max_connections: config.max_connections,
                max_total: config.max_total_connections,
                idle_timeout: config.idle_timeout,
            }),
            rr_sizes: Cell::new(None),
            write_buffers: BufferCache::new(WRITE_BUFFER),
            searched: Searched::default(),
        }
    }
}

impl RequestExecutor for TcpExecutor {
    type Spec = TcpRequestSpec;
    type PacketSource = netanvil_types::NoopPacketSource;

    async fn execute(&self, spec: &TcpRequestSpec, context: &RequestContext) -> ExecutionResult {
        let attempt = Attempt::start();
        attempt
            .run(context, self.request_timeout, self.request(spec, &attempt))
            .await
    }

    fn connection_use(&self) -> Option<ConnectionUse> {
        Some(self.pool.connection_use())
    }

    fn update_targets(&self, targets: &Targets) {
        let current: HashSet<_> = targets.addrs().iter().collect();
        self.pool.retire(|target| current.contains(target));
    }
}

impl TcpExecutor {
    async fn request(
        &self,
        spec: &TcpRequestSpec,
        attempt: &Attempt,
    ) -> Result<(), ExecutionError> {
        check(spec)?;
        let agreement = self.agreement(spec);
        // Encoded first, so that a request that cannot be sent does not cost a
        // connection.
        let mut message = Message::new(self.write_buffers.take());
        append_payload(&mut message, spec, agreement.rr_sizes, &self.searched)?;

        // What is written on a connection opened with Fast Open may never arrive.
        // Without a reply to wait for, that would go unnoticed.
        let waits = agreement.rr_sizes == RrSizes::PerRequest
            || (!agreement.drained && reply_len(spec, message.len()) > 0);
        let mut lease = self.checkout(&agreement, waits, attempt).await?;
        let conn = lease.conn();
        let first = conn.uses.completed == 0;
        let per_request_sizes = agreement.rr_sizes == RrSizes::PerRequest;
        if first && spec.mode != TcpTestMode::Echo {
            // In one write with the payload: with TCP_NODELAY, separate writes
            // would be separate packets.
            message.prepend(&protocol::encode_header(spec, per_request_sizes));
        }

        let to_write = message.len();
        let concurrent = spec.mode == TcpTestMode::Echo && to_write > SEQUENTIAL_ECHO_LIMIT;
        let fast_open = first && conn.fast_open;
        let TcpConn {
            stream, inbound, ..
        } = conn;
        let stream = &*stream;
        let write = async {
            let BufResult(result, buf) = message
                .write_to(&mut Metered::new(stream, Some(attempt)))
                .await;
            result.map_err(|e| classify_io("write", e))?;
            attempt.sent();
            Ok(buf)
        };
        let read = async {
            if first && per_request_sizes {
                expect_sizes_ack(stream, inbound, attempt).await?;
            }
            let body = self.keep_response_bodies.then(Vec::new);
            receive(stream, inbound, spec, to_write, attempt, body).await
        };
        let exchange = async {
            if concurrent {
                attempt.write_started();
                return futures::try_join!(write, read);
            }
            Ok((write.await?, read.await?))
        };
        let (buf, ()) = match exchange.await {
            Err(e) if fast_open => return Err(classify_fast_open(stream, e)),
            result => result?,
        };
        if fast_open {
            attempt.fast_open(fast_open_outcome(stream));
        }

        self.write_buffers.give(buf);
        let may_continue = self.reuse.completed(&mut conn.uses);
        if spec.mode != TcpTestMode::CRR && may_continue {
            lease.release();
        }
        Ok(())
    }

    /// Get a connection on which the server expects this kind of request. `waits`
    /// says whether the request has a reply to wait for.
    async fn checkout(
        &self,
        agreement: &Agreement,
        waits: bool,
        attempt: &Attempt,
    ) -> Result<Lease<Agreement, TcpConn>, ExecutionError> {
        let vacancy = match self.pool.acquire_for(agreement, attempt).await? {
            Checkout::Reused(lease) => return Ok(lease),
            Checkout::Vacant(vacancy) => vacancy,
        };
        let connecting = netanvil_clock::now();
        let options = ConnectOptions {
            fast_open: self.connect.fast_open && waits,
            ..self.connect.clone()
        };
        let stream = match agreement.mode {
            TcpTestMode::Sink | TcpTestMode::Bidir => options.tcp_stream_socket(agreement.target),
            _ => options.tcp_socket(agreement.target),
        };
        let mut lease = vacancy.fill(TcpConn {
            stream: stream.map_err(classify_connect)?,
            inbound: match agreement.mode {
                TcpTestMode::Source => Inbound::Stream(StreamReader::new()),
                _ => Inbound::Replies(StreamReader::new()),
            },
            uses: self.reuse.start(),
            fast_open: options.fast_open,
        });
        let conn = lease.conn();
        connect(&conn.stream, agreement.target)
            .await
            .map_err(classify_connect)?;
        attempt.connected(netanvil_clock::since(connecting));
        if agreement.drained {
            conn.inbound = Inbound::Drained(Drain::spawn(&conn.stream));
        }
        let may_be_reused = agreement.mode != TcpTestMode::CRR && self.reuse.allows_reuse();
        lease.in_time(attempt, may_be_reused)
    }

    fn agreement(&self, spec: &TcpRequestSpec) -> Agreement {
        Agreement {
            target: spec.target,
            mode: spec.mode,
            drained: match spec.mode {
                TcpTestMode::Echo => !spec.expect_response,
                TcpTestMode::Sink | TcpTestMode::Bidir => true,
                TcpTestMode::RR | TcpTestMode::CRR | TcpTestMode::Source => false,
            },
            rr_sizes: self.rr_sizes(spec),
            latency_us: spec.latency_us,
            error_rate: spec.error_rate,
        }
    }

    /// Decide how to tell the server the sizes of this RR transaction.
    ///
    /// While all requests are the same size, the connection header is enough
    /// and nothing but payload goes over the wire. The first request that
    /// differs switches to connections on which each request states its sizes.
    fn rr_sizes(&self, spec: &TcpRequestSpec) -> RrSizes {
        if spec.mode != TcpTestMode::RR {
            return RrSizes::NotApplicable;
        }
        let this = RrSizes::Fixed(spec.request_size, spec.response_size);
        let sizes = match self.rr_sizes.get() {
            // The server cannot see a request of zero bytes.
            _ if spec.request_size == 0 => RrSizes::PerRequest,
            None => this,
            Some(seen) if seen == this => this,
            Some(_) => RrSizes::PerRequest,
        };
        self.rr_sizes.set(Some(sizes));
        sizes
    }
}

/// Reject requests that could only hang or mislead the server.
fn check(spec: &TcpRequestSpec) -> Result<(), ExecutionError> {
    let problem = match spec.mode {
        TcpTestMode::Echo
            if spec.payload.is_empty()
                && spec.expect_response
                && matches!(spec.framing, TcpFraming::Raw) =>
        {
            "raw echo needs a payload: there is no reply to an empty one"
        }
        TcpTestMode::Sink | TcpTestMode::Bidir if chunk_size(spec) == 0 => {
            "sink and bidir modes need a payload or a request size"
        }
        TcpTestMode::Source if spec.response_size == 0 => "source mode needs a response size",
        _ => return Ok(()),
    };
    Err(invalid_request(problem))
}

/// Bytes to send per request in the streaming modes.
fn chunk_size(spec: &TcpRequestSpec) -> usize {
    match spec.request_size {
        0 => spec.payload.len(),
        size => size.into(),
    }
}

/// Append this request's data to `message`.
fn append_payload(
    message: &mut Message,
    spec: &TcpRequestSpec,
    rr_sizes: RrSizes,
    searched: &Searched,
) -> Result<(), ExecutionError> {
    let size = match spec.mode {
        TcpTestMode::Echo => {
            return framing::encode_frame(message, &spec.payload, &spec.framing, searched);
        }
        TcpTestMode::Source => 0,
        TcpTestMode::RR | TcpTestMode::CRR => spec.request_size.into(),
        TcpTestMode::Sink | TcpTestMode::Bidir => chunk_size(spec),
    };
    if rr_sizes == RrSizes::PerRequest {
        protocol::encode_request_sizes(message, spec.request_size, spec.response_size);
    }
    let from_payload = size.min(spec.payload.len());
    message.push(&spec.payload.slice(..from_payload));
    message.pad(size - from_payload);
    Ok(())
}

/// How much `spec` expects back, if an echo is as large as the request. `written`
/// is the size of the request on the wire.
fn reply_len(spec: &TcpRequestSpec, written: usize) -> usize {
    match spec.mode {
        TcpTestMode::Echo => written,
        _ => spec.response_size as usize,
    }
}

/// Receive what `spec` expects back. `written` is the size of the request on
/// the wire. If there is a `body`, the content of the reply is collected in it
/// and becomes part of the result, unless the mode has no replies.
async fn receive(
    stream: &compio::net::TcpStream,
    inbound: &mut Inbound,
    spec: &TcpRequestSpec,
    written: usize,
    attempt: &Attempt,
    mut body: Option<Vec<u8>>,
) -> Result<(), ExecutionError> {
    let reader = match inbound {
        Inbound::Drained(drain) => {
            attempt.received(drain.take_received());
            if drain.is_closed() {
                return Err(ExecutionError::Protocol("connection closed by peer".into()));
            }
            return Ok(());
        }
        Inbound::Replies(reader) | Inbound::Stream(reader) => reader,
    };
    let expected = reply_len(spec, written);
    if expected == 0 {
        return Ok(());
    }

    // A read from an endless stream may bring what the next request asks for, and
    // which counts there.
    let is_endless = spec.mode == TcpTestMode::Source;
    let mut stream = Metered::new(stream, (!is_endless).then_some(attempt));
    let mut collect = |part: &[u8]| {
        if let Some(body) = &mut body {
            body.extend_from_slice(part);
        }
    };
    let read = async {
        if reader.buffered().is_empty() {
            reader.fill(&mut stream, expected).await?;
        }
        attempt.first_byte();
        if spec.mode != TcpTestMode::Echo {
            let consumed = |part: &[u8]| match is_endless {
                true => attempt.received(part.len() as u64),
                false => collect(part),
            };
            return reader.skip(&mut stream, expected, consumed).await;
        }
        let max = spec.response_max_bytes;
        let raw = matches!(spec.framing, TcpFraming::Raw);
        attempt.framed_reply(raw.then_some(expected as u64), mismatch_hint(&spec.framing));
        let incomplete = raw && reader.buffered().len() < expected;
        let read = framing::read_framed(&mut stream, reader, &spec.framing, written, max, collect);
        if incomplete {
            warn_if_stalled(read, expected, attempt).await
        } else {
            read.await
        }
    };
    read.await.map_err(|e| {
        let partial = attempt.bytes_received();
        match e.kind() {
            io::ErrorKind::UnexpectedEof if partial > 0 && spec.mode == TcpTestMode::Echo => {
                ExecutionError::Protocol(format!(
                    "read: {e} after {partial} bytes of an incomplete reply: {}",
                    mismatch_hint(&spec.framing)
                ))
            }
            _ => classify_io("read", e),
        }
    })?;

    if !is_endless && !reader.buffered().is_empty() {
        let hint = match spec.mode {
            TcpTestMode::Echo => framing::surplus_hint(&spec.framing),
            _ => "the server does not follow the test protocol",
        };
        return Err(ExecutionError::Protocol(format!(
            "{} bytes received after a complete reply of {} bytes: {hint}",
            reader.buffered().len(),
            attempt.bytes_received() - reader.buffered().len() as u64,
        )));
    }
    if let Some(body) = body.filter(|_| !is_endless) {
        attempt.body(body);
    }
    Ok(())
}

/// Drive `read`, and tell the user once if the rest of a reply does not come.
///
/// The request fails with the same explanation, but only at its timeout, which
/// may be later than the end of the test.
async fn warn_if_stalled(
    read: impl Future<Output = io::Result<()>>,
    expected: usize,
    attempt: &Attempt,
) -> io::Result<()> {
    static WARNED: Once = Once::new();
    let mut read = pin!(read);
    while !WARNED.is_completed() {
        if let Ok(result) = netanvil_clock::timeout(REPLY_STALLED, read.as_mut()).await {
            return result;
        }
        if attempt.stalled_for(REPLY_STALLED / 2) {
            WARNED.call_once(|| {
                tracing::warn!(
                    "a reply stopped after {} of {expected} bytes: {}",
                    attempt.bytes_received(),
                    mismatch_hint(&TcpFraming::Raw)
                );
            });
        }
    }
    read.await
}

/// Check that the server understood that sizes come with each request. One
/// that did not would answer with the wrong sizes, which looks like a stall.
async fn expect_sizes_ack(
    stream: &compio::net::TcpStream,
    inbound: &mut Inbound,
    attempt: &Attempt,
) -> Result<(), ExecutionError> {
    let Inbound::Replies(reader) = inbound else {
        unreachable!("RR connections carry replies");
    };
    let expected = protocol::REQUEST_SIZES_ACK;
    let mut stream = Metered::new(stream, Some(attempt));
    let ack = reader.take(&mut stream, expected.len()).await;
    if ack.map_err(|e| classify_io("read", e))? != expected {
        return Err(ExecutionError::Protocol(
            "the server does not support RR requests of varying or zero size; \
             update netanvil-test-server or use fixed sizes"
                .into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[compio::test]
    async fn only_connections_with_replies_send_small_packets_at_once() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let executor = TcpExecutor::new();
        for (mode, nodelay) in [
            (TcpTestMode::Echo, true),
            (TcpTestMode::RR, true),
            (TcpTestMode::CRR, true),
            (TcpTestMode::Source, true),
            (TcpTestMode::Sink, false),
            (TcpTestMode::Bidir, false),
        ] {
            let agreement = executor.agreement(&TcpRequestSpec {
                target: listener.local_addr().unwrap(),
                payload: "ping".into(),
                framing: TcpFraming::Raw,
                expect_response: true,
                response_max_bytes: 0,
                mode,
                request_size: 4,
                response_size: 4,
                latency_us: None,
                error_rate: None,
            });
            let attempt = Attempt::start();
            let mut lease = executor.checkout(&agreement, true, &attempt).await.unwrap();
            assert_eq!(lease.conn().stream.nodelay().unwrap(), nodelay, "{mode}");
        }
    }
}
