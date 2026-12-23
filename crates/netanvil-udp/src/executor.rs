//! UDP request executor implementing [`RequestExecutor`].

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::pin;
use std::rc::Rc;
use std::time::{Duration, Instant};

use compio::buf::BufResult;
use compio::net::UdpSocket;
use compio::time::timeout_at;
use futures::future::{select, Either};
use netanvil_net::{
    classify_connect, classify_io, probe, Attempt, BufferCache, Checkout, ConnectOptions, Pool,
    PoolConfig, Reusable, SocketState,
};
use netanvil_types::target::Targets;
use netanvil_types::{
    ClientError, ExecutionError, ExecutionResult, RequestContext, RequestExecutor, UdpMatching,
};

use crate::channel::{Channel, Reply, MAX_DATAGRAM, SEQ_LEN};
use crate::loss_tracker::{LossTracker, UdpPacketSource};
use crate::reclaim::{Reclaimer, Waiting};
use crate::spec::UdpRequestSpec;

/// Initial capacity of the buffers datagrams are assembled in.
const SEND_BUFFER: usize = 2 * 1024;

/// Fits the usual limit of 1024 file descriptors on machines with a few cores.
const DEFAULT_MAX_SOCKETS: usize = 128;

/// Configuration of a [`UdpExecutor`].
#[derive(Debug, Clone)]
pub struct UdpConfig {
    /// A reply that takes longer than this is counted as lost.
    pub request_timeout: Duration,
    pub matching: UdpMatching,
    /// Sockets open at once per core, over all targets, for
    /// [`UdpMatching::Raw`] requests that expect a reply. 0 = unlimited.
    /// [`netanvil_net::socket_budget`] is what this machine allows.
    pub max_sockets: usize,
    /// How long a request can count on its socket once all of them are taken.
    ///
    /// When another request needs a socket, the one that has waited longest
    /// for its reply fails with [`ClientError::GaveUp`] if a request sent this
    /// much later has been answered already: its reply is then most likely
    /// lost, but as nobody waited long enough to be sure, it does not count as
    /// lost. While a target answers nothing at all, only one request per
    /// `loss_timeout` is given up, to notice when it comes back.
    ///
    /// A request that does not get a socket within twice this time fails with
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
            max_sockets: DEFAULT_MAX_SOCKETS,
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
    exclusive: Pool<SocketAddr, ExclusiveSocket>,
    /// Requests that have an exclusive socket and wait for the reply.
    reclaimer: Reclaimer,
    /// Sockets for raw datagrams nobody expects a reply to.
    outbound: PerTarget<UdpSocket>,
    channels: PerTarget<Channel>,
    send_buffers: BufferCache,
    receive_buffers: BufferCache,
}

struct ExclusiveSocket {
    socket: UdpSocket,
    /// The requests to the same target that wait for a reply.
    waiting: Rc<Waiting>,
}

impl Reusable for ExclusiveSocket {
    fn is_reusable(&self) -> bool {
        // A queued datagram is a second reply to an earlier request.
        probe(&self.socket) == SocketState::Quiet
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

    /// Requests that use a removed entry keep it until they are done.
    fn retain(&self, keep: impl Fn(&SocketAddr) -> bool) {
        self.0.borrow_mut().retain(|target, _| keep(target));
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

    /// The request stopped waiting although the reply may still come.
    fn left_open(&self) {
        self.tracker.borrow_mut().leave_open(self.seq);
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
            reclaimer: Reclaimer::new(config.loss_timeout),
            exclusive: Pool::new(PoolConfig {
                max_connections: 0,
                max_total: config.max_sockets,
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

    fn update_targets(&self, targets: &Targets) {
        let current: HashSet<_> = targets.addrs().iter().copied().collect();
        let keep = |target: &SocketAddr| current.contains(target);
        self.exclusive.retire(keep);
        self.reclaimer.retain(keep);
        self.outbound.retain(keep);
        self.channels.retain(keep);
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
                let socket = self.open(spec.target).await?;
                let waiting = self.reclaimer.waiting(spec.target);
                vacancy.fill(ExclusiveSocket { socket, waiting })
            }
        };
        let ExclusiveSocket { socket, waiting } = lease.conn();

        let datagram = Datagram::new(&self.tracker);
        self.send(socket, None, &spec.payload, attempt)
            .await
            .map_err(|e| classify_io("send", e))?;
        datagram.sent();

        let mut give_up = self.reclaimer.sent(waiting);
        let received = {
            let receive = pin!(socket.recv(self.receive_buffers.take()));
            match select(receive, &mut give_up).await {
                Either::Left((received, _)) => received,
                Either::Right((after, _)) => {
                    datagram.left_open();
                    return Err(ClientError::GaveUp { after }.into());
                }
            }
        };
        let BufResult(result, buf) = received;
        self.receive_buffers.give(buf);
        let len = result.map_err(|e| classify_io("receive", e))?;
        datagram.answered();
        give_up.answered(waiting);
        attempt.first_byte();
        attempt.received(len.min(spec.response_max_bytes) as u64);
        lease.release();
        self.reclaimer.reclaim(self.exclusive.waiting());
        Ok(())
    }

    /// Get a socket that no other request uses, waiting for one if necessary.
    async fn exclusive_socket(
        &self,
        target: SocketAddr,
        attempt: &Attempt,
    ) -> Result<Checkout<SocketAddr, ExclusiveSocket>, ExecutionError> {
        if let Some(checkout) = self.exclusive.try_acquire(&target) {
            return Ok(checkout);
        }
        let limit = self.exclusive.exhausted_limit(&target);
        attempt.queued(limit);
        let start = Instant::now();
        let mut acquire = pin!(self.exclusive.acquire(&target));
        let mut waiting = self.exclusive.waiting() + 1;
        // Replies free sockets while they arrive. In case none do, look again
        // after a while, but only once: each of many queued requests does.
        for patience in [1, 2] {
            self.reclaimer.reclaim(waiting);
            let until = start + patience * self.config.loss_timeout;
            if let Ok(checkout) = timeout_at(until, acquire.as_mut()).await {
                attempt.dequeued();
                return Ok(checkout);
            }
            waiting = self.exclusive.waiting();
        }
        Err(ClientError::PoolExhausted { limit }.into())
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
}
