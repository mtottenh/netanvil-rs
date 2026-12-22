//! UDP request executor implementing [`RequestExecutor`].

use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::rc::Rc;
use std::time::Duration;

use compio::buf::BufResult;
use compio::net::UdpSocket;
use netanvil_net::{
    classify_connect, classify_io, probe, Attempt, BufferCache, Checkout, ConnectOptions, Pool,
    PoolConfig, Reusable, SocketState,
};
use netanvil_types::{ExecutionError, ExecutionResult, RequestContext, RequestExecutor};

use crate::channel::{Channel, Reply, MAX_DATAGRAM, SEQ_LEN};
use crate::loss_tracker::{LossTracker, UdpPacketSource};
use crate::spec::UdpRequestSpec;

/// Initial capacity of the buffers datagrams are assembled in.
const SEND_BUFFER: usize = 2 * 1024;

/// How replies are matched to requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UdpMatching {
    /// Datagrams contain exactly the payload of the request. Since nothing in
    /// a reply says what it answers, a request that expects one has a socket
    /// of its own until it arrives.
    ///
    /// This is the default because it works with any service.
    #[default]
    Raw,
    /// Datagrams start with an 8-byte big-endian sequence number, which the
    /// server must return at the start of its reply, as an echo server does.
    /// All requests to a target share one socket, so this scales to far more
    /// requests in flight and recognises late and duplicate replies.
    Sequenced,
}

/// Configuration of a [`UdpExecutor`].
#[derive(Debug, Clone)]
pub struct UdpConfig {
    /// A reply that takes longer than this is counted as lost.
    pub request_timeout: Duration,
    pub matching: UdpMatching,
    /// Sockets open at once per core for [`UdpMatching::Raw`] requests that
    /// expect a reply. Requests beyond that wait, which counts as latency.
    /// 0 = unlimited.
    pub max_sockets: usize,
    /// Local address to send from.
    pub source_addr: Option<IpAddr>,
}

impl Default for UdpConfig {
    fn default() -> Self {
        Self {
            request_timeout: Duration::from_secs(5),
            matching: UdpMatching::default(),
            max_sockets: 512,
            source_addr: None,
        }
    }
}

/// UDP executor with per-core loss tracking.
///
/// Sockets are connected to their target: the kernel then filters out
/// datagrams from elsewhere, looks up the route once, and reports an
/// unreachable port as an error.
///
/// A datagram whose reply does not arrive within the request timeout is lost.
/// See [`UdpMatching`] for how replies are attributed.
pub struct UdpExecutor {
    config: UdpConfig,
    connect: ConnectOptions,
    tracker: Rc<RefCell<LossTracker>>,
    /// Sockets with at most one request in flight.
    exclusive: Pool<SocketAddr, ExclusiveSocket>,
    /// Sockets for raw datagrams nobody expects a reply to.
    outbound: PerTarget<UdpSocket>,
    channels: PerTarget<Channel>,
    send_buffers: BufferCache,
    receive_buffers: BufferCache,
}

struct ExclusiveSocket(UdpSocket);

impl Reusable for ExclusiveSocket {
    fn is_reusable(&self) -> bool {
        // A queued datagram is a second reply to an earlier request.
        probe(&self.0) == SocketState::Quiet
    }
}

/// Something shared by all requests to a target.
struct PerTarget<T>(RefCell<HashMap<SocketAddr, Rc<T>>>);

impl<T> PerTarget<T> {
    fn new() -> Self {
        Self(RefCell::default())
    }

    async fn get_or_open(
        &self,
        target: SocketAddr,
        usable: impl Fn(&T) -> bool,
        open: impl Future<Output = Result<T, ExecutionError>>,
    ) -> Result<Rc<T>, ExecutionError> {
        let existing = || self.0.borrow().get(&target).filter(|t| usable(t)).cloned();
        if let Some(existing) = existing() {
            return Ok(existing);
        }
        let opened = Rc::new(open.await?);
        // Another request may have been faster.
        if let Some(existing) = existing() {
            return Ok(existing);
        }
        self.0.borrow_mut().insert(target, opened.clone());
        Ok(opened)
    }
}

/// A numbered datagram. Lost if dropped after being sent but not answered,
/// which covers timeouts, errors and cancellation.
struct Datagram<'a> {
    tracker: &'a RefCell<LossTracker>,
    seq: u64,
}

impl<'a> Datagram<'a> {
    fn new(tracker: &'a RefCell<LossTracker>) -> Self {
        let seq = tracker.borrow_mut().reserve();
        Self { tracker, seq }
    }

    fn sent(&self) {
        self.tracker.borrow_mut().on_sent(self.seq, true);
    }

    fn answered(&self) {
        self.tracker.borrow_mut().on_receive(self.seq);
    }

    /// No reply is expected, so there is nothing to give up on.
    fn sent_without_expectation(self) {
        self.tracker.borrow_mut().on_sent(self.seq, false);
        std::mem::forget(self);
    }
}

impl Drop for Datagram<'_> {
    fn drop(&mut self) {
        self.tracker.borrow_mut().give_up(self.seq);
    }
}

impl Default for UdpExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl UdpExecutor {
    pub fn new() -> Self {
        Self::with_config(UdpConfig::default())
    }

    pub fn with_timeout(timeout: Duration) -> Self {
        Self::with_config(UdpConfig {
            request_timeout: timeout,
            ..Default::default()
        })
    }

    pub fn with_config(config: UdpConfig) -> Self {
        Self {
            connect: ConnectOptions {
                source_addr: config.source_addr,
                ..Default::default()
            },
            tracker: Rc::new(RefCell::new(LossTracker::new())),
            exclusive: Pool::new(PoolConfig {
                max_connections: config.max_sockets,
                idle_timeout: None,
            }),
            outbound: PerTarget::new(),
            channels: PerTarget::new(),
            send_buffers: BufferCache::new(SEND_BUFFER),
            receive_buffers: BufferCache::new(MAX_DATAGRAM),
            config,
        }
    }
}

impl RequestExecutor for UdpExecutor {
    type Spec = UdpRequestSpec;
    type PacketSource = UdpPacketSource;

    fn packet_counter_source(&self) -> Option<UdpPacketSource> {
        Some(UdpPacketSource(self.tracker.clone()))
    }

    async fn execute(&self, spec: &UdpRequestSpec, context: &RequestContext) -> ExecutionResult {
        let attempt = Attempt::start();
        let request = async {
            match (self.config.matching, spec.expect_response) {
                (UdpMatching::Raw, true) => self.raw_exchange(spec, &attempt).await,
                (UdpMatching::Raw, false) => self.raw_send(spec, &attempt).await,
                (UdpMatching::Sequenced, _) => self.sequenced(spec, &attempt).await,
            }
        };
        attempt
            .run(context, self.config.request_timeout, request)
            .await
    }
}

impl UdpExecutor {
    async fn open(&self, target: SocketAddr) -> Result<UdpSocket, ExecutionError> {
        self.connect
            .connect_udp(target)
            .await
            .map_err(classify_connect)
    }

    async fn raw_exchange(
        &self,
        spec: &UdpRequestSpec,
        attempt: &Attempt,
    ) -> Result<(), ExecutionError> {
        attempt.queued(self.exclusive.limit());
        let checkout = self.exclusive.acquire(&spec.target).await;
        attempt.dequeued();
        let mut lease = match checkout {
            Checkout::Reused(lease) => lease,
            Checkout::Vacant(vacancy) => {
                vacancy.fill(ExclusiveSocket(self.open(spec.target).await?))
            }
        };
        let socket = &lease.conn().0;

        let datagram = Datagram::new(&self.tracker);
        self.send(socket, None, &spec.payload, attempt)
            .await
            .map_err(|e| classify_io("send", e))?;
        datagram.sent();

        let BufResult(result, buf) = socket.recv(self.receive_buffers.take()).await;
        self.receive_buffers.give(buf);
        let len = result.map_err(|e| classify_io("receive", e))?;
        datagram.answered();
        attempt.first_byte();
        attempt.received(len.min(spec.response_max_bytes) as u64);
        lease.release();
        Ok(())
    }

    async fn raw_send(
        &self,
        spec: &UdpRequestSpec,
        attempt: &Attempt,
    ) -> Result<(), ExecutionError> {
        let open = self.open(spec.target);
        let socket = self.outbound.get_or_open(spec.target, |_| true, open);
        let socket = socket.await?;

        let datagram = Datagram::new(&self.tracker);
        let mut refused = None;
        let mut result = self.send(&socket, None, &spec.payload, attempt).await;
        if let Err(e) = result {
            if e.kind() != io::ErrorKind::ConnectionRefused {
                return Err(classify_io("send", e));
            }
            // The kernel reports that an earlier datagram was refused, instead
            // of sending this one. Send it, or only every other request would
            // reach the target; but the target is known not to listen.
            refused = Some(e);
            result = self.send(&socket, None, &spec.payload, attempt).await;
        }
        result.map_err(|e| classify_io("send", e))?;
        datagram.sent_without_expectation();
        refused.map_or(Ok(()), |e| Err(classify_io("send", e)))
    }

    async fn sequenced(
        &self,
        spec: &UdpRequestSpec,
        attempt: &Attempt,
    ) -> Result<(), ExecutionError> {
        let open = async {
            let socket = self.open(spec.target).await?;
            Ok(Channel::open(socket, self.tracker.clone()))
        };
        let usable = |channel: &Channel| !channel.is_closed();
        let channel = self.channels.get_or_open(spec.target, usable, open).await?;

        let datagram = Datagram::new(&self.tracker);
        let seq = datagram.seq;
        // Registered before sending: the reply can be faster than the
        // completion of the send.
        let mut expectation = spec.expect_response.then(|| channel.expect(seq));

        let mut result = self
            .send(channel.socket(), Some(seq), &spec.payload, attempt)
            .await;
        if let Err(e) = &result {
            if e.kind() == io::ErrorKind::ConnectionRefused {
                // About earlier datagrams; this one was not sent.
                channel.refused(e, Some(seq));
                result = self
                    .send(channel.socket(), Some(seq), &spec.payload, attempt)
                    .await;
            }
        }
        result.map_err(|e| classify_io("send", e))?;

        let Some(expectation) = &mut expectation else {
            datagram.sent_without_expectation();
            return match channel.take_error() {
                Some(e) => Err(classify_io("send", e)),
                None => Ok(()),
            };
        };
        datagram.sent();
        match expectation.reply().await {
            Reply::Received(len) => {
                attempt.first_byte();
                attempt.received(len.min(spec.response_max_bytes) as u64);
                Ok(())
            }
            Reply::Failed(e) => Err(classify_io("receive", e)),
        }
    }

    /// Send one datagram, starting with `seq` if there is one.
    async fn send(
        &self,
        socket: &UdpSocket,
        seq: Option<u64>,
        payload: &[u8],
        attempt: &Attempt,
    ) -> io::Result<()> {
        let mut buf = self.send_buffers.take();
        buf.reserve(SEQ_LEN + payload.len());
        if let Some(seq) = seq {
            buf.extend_from_slice(&seq.to_be_bytes());
        }
        buf.extend_from_slice(payload);
        let BufResult(result, buf) = socket.send(buf).await;
        self.send_buffers.give(buf);
        attempt.sent(result? as u64);
        Ok(())
    }
}
