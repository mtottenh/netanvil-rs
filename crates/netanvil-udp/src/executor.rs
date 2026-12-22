//! UDP request executor implementing [`RequestExecutor`].

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::pin;
use std::rc::Rc;
use std::sync::Once;
use std::time::{Duration, Instant};

use compio::buf::BufResult;
use compio::net::UdpSocket;
use compio::time::timeout_at;
use futures::future::{select, Either};
use netanvil_net::{
    classify_connect, classify_io, oneshot, probe, socket_budget, Attempt, BufferCache, Checkout,
    ConnectOptions, Key, Pool, PoolConfig, Receiver, Reusable, Sender, SocketState,
};
use netanvil_types::{
    ClientError, ExecutionError, ExecutionResult, RequestContext, RequestExecutor,
};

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
    /// Sockets open at once per core, over all targets, for
    /// [`UdpMatching::Raw`] requests that expect a reply. 0 = unlimited. By
    /// default, a share of the file descriptor limit, see [`socket_budget`].
    pub max_sockets: usize,
    /// How long a request may keep its socket once all of them are taken.
    ///
    /// Without sockets to spare, waiting the whole request timeout for replies
    /// that were lost would leave none for requests that will be answered.
    /// So when another request needs a socket, the one that has waited
    /// longest is counted as lost if it has waited for this long. Below the
    /// limit, this has no effect.
    ///
    /// A request that did not get a socket within twice this time, in which
    /// every socket had to change hands at least once, fails with
    /// [`ClientError::PoolExhausted`].
    pub loss_timeout: Duration,
    /// Local address to send from.
    pub source_addr: Option<IpAddr>,
}

impl Default for UdpConfig {
    fn default() -> Self {
        Self {
            request_timeout: Duration::from_secs(5),
            matching: UdpMatching::default(),
            max_sockets: socket_budget(),
            loss_timeout: Duration::from_secs(1),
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
///
/// A socket whose request got no reply is closed, so that a late one finds
/// nobody: the next request has another local port. (Unless the kernel happens
/// to pick the same one of some 28,000 again before the reply arrives.)
/// A duplicate of a reply that did arrive is noticed if it is there when the
/// socket is used again, but in raw mode, one that comes later than that is
/// indistinguishable from the reply to the next request.
pub struct UdpExecutor {
    config: UdpConfig,
    connect: ConnectOptions,
    tracker: Rc<RefCell<LossTracker>>,
    /// Sockets with at most one request in flight.
    exclusive: Pool<ExclusiveKey, ExclusiveSocket>,
    /// Requests that have an exclusive socket and wait for the reply.
    awaiting: RefCell<VecDeque<Awaiting>>,
    /// Sockets for raw datagrams nobody expects a reply to.
    outbound: PerTarget<UdpSocket>,
    channels: PerTarget<Channel>,
    send_buffers: BufferCache,
    receive_buffers: BufferCache,
}

struct ExclusiveSocket(UdpSocket);

/// Sockets are looked up by target, but the limit applies to all of them
/// together: file descriptors are what is scarce, whatever the target.
#[derive(Clone, PartialEq, Eq)]
struct ExclusiveKey(SocketAddr);

impl Key for ExclusiveKey {
    type Scope = ();

    fn scope(&self) {}
}

/// A request waiting for its reply.
struct Awaiting {
    since: Instant,
    /// Tells it to give up. Abandoned once the reply arrived.
    give_up: Sender<()>,
}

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
            awaiting: RefCell::default(),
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
        let mut lease = match self.exclusive_socket(spec.target, attempt).await? {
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

        let received = {
            let receive = pin!(socket.recv(self.receive_buffers.take()));
            match select(receive, self.told_to_give_up()).await {
                Either::Left((received, _)) => received,
                // Reported as what it is, a reply that did not come in time.
                Either::Right(_) => return Err(ExecutionError::Timeout),
            }
        };
        let BufResult(result, buf) = received;
        self.receive_buffers.give(buf);
        let len = result.map_err(|e| classify_io("receive", e))?;
        datagram.answered();
        attempt.first_byte();
        attempt.received(len.min(spec.response_max_bytes) as u64);
        lease.release();
        Ok(())
    }

    /// Get a socket that no other request uses, taking one from a request that
    /// has waited too long for its reply if necessary.
    async fn exclusive_socket(
        &self,
        target: SocketAddr,
        attempt: &Attempt,
    ) -> Result<Checkout<ExclusiveKey, ExclusiveSocket>, ExecutionError> {
        let key = ExclusiveKey(target);
        if let Some(checkout) = self.exclusive.try_acquire(&key) {
            return Ok(checkout);
        }
        let limit = self.exclusive.limit();
        attempt.queued(limit);
        let deadline = Instant::now() + 2 * self.config.loss_timeout;
        let mut acquire = pin!(self.exclusive.acquire(&key));
        // Each waiting request reclaims one socket at most, so there are never
        // more reclaimed than needed.
        loop {
            let now = Instant::now();
            // Nobody waits for a reply while all sockets are still being opened
            // or written to.
            let overdue_at = self
                .longest_waiting_overdue_at()
                .unwrap_or(now + self.config.loss_timeout);
            if overdue_at <= now {
                self.reclaim_longest_waiting();
                break;
            }
            if overdue_at >= deadline {
                break;
            }
            if let Ok(checkout) = timeout_at(overdue_at, acquire.as_mut()).await {
                attempt.dequeued();
                return Ok(checkout);
            }
        }
        let checkout = timeout_at(deadline, acquire)
            .await
            .map_err(|_| ClientError::PoolExhausted { limit })?;
        attempt.dequeued();
        Ok(checkout)
    }

    /// Register a request that starts waiting for its reply. Resolves when it
    /// has to give up.
    fn told_to_give_up(&self) -> Receiver<()> {
        let (give_up, told) = oneshot();
        let mut awaiting = self.awaiting.borrow_mut();
        // Answered requests are only removed from the front. Behind a request
        // whose reply is lost they pile up, so remove them all now and then.
        if awaiting.len() >= 2 * self.exclusive.open().max(64) {
            awaiting.retain(|a| !a.give_up.is_abandoned());
        }
        awaiting.push_back(Awaiting {
            since: Instant::now(),
            give_up,
        });
        told
    }

    /// When the request that has waited longest for its reply may lose its
    /// socket to another.
    fn longest_waiting_overdue_at(&self) -> Option<Instant> {
        let mut awaiting = self.awaiting.borrow_mut();
        while awaiting.front()?.give_up.is_abandoned() {
            awaiting.pop_front();
        }
        Some(awaiting.front()?.since + self.config.loss_timeout)
    }

    fn reclaim_longest_waiting(&self) {
        static WARNED: Once = Once::new();
        WARNED.call_once(|| {
            tracing::warn!(
                "all {} UDP sockets of this core are waiting for replies; \
                 replies are now given up after {:?} to free sockets for other requests",
                self.exclusive.limit(),
                self.config.loss_timeout
            );
        });
        if let Some(longest) = self.awaiting.borrow_mut().pop_front() {
            let _ = longest.give_up.send(());
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[compio::test]
    async fn closed_channel_is_replaced() {
        let server = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let target = server.local_addr().unwrap();
        let executor = UdpExecutor::with_config(UdpConfig {
            matching: UdpMatching::Sequenced,
            ..Default::default()
        });
        let spec = UdpRequestSpec {
            target,
            payload: b"ping".to_vec(),
            expect_response: false,
            response_max_bytes: 0,
        };
        let channel = || executor.channels.0.borrow()[&target].clone();
        let send = || async { executor.sequenced(&spec, &Attempt::start()).await.unwrap() };

        send().await;
        let first = channel();
        send().await;
        assert!(Rc::ptr_eq(&first, &channel()));
        first.close();
        send().await;
        assert!(!Rc::ptr_eq(&first, &channel()));
    }

    #[test]
    fn answered_requests_do_not_pile_up_behind_a_lost_one() {
        let executor = UdpExecutor::new();
        let _lost = executor.told_to_give_up();
        for _ in 0..100_000 {
            drop(executor.told_to_give_up());
        }
        assert!(executor.awaiting.borrow().len() <= 128);
        assert!(executor.longest_waiting_overdue_at().is_some());
    }
}
