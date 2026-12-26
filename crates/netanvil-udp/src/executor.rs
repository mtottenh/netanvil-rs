//! UDP request executor implementing [`RequestExecutor`].

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::pin;
use std::rc::Rc;
use std::time::Duration;

use bytes::Bytes;
use compio::buf::BufResult;
use compio::net::UdpSocket;
use netanvil_net::{
    classify_connect, classify_io, Attempt, BufferCache, ConnectOptions, ExclusiveSocket, Message,
    UdpSockets, DEFAULT_MAX_SOCKETS, MAX_DATAGRAM,
};
use netanvil_types::target::Targets;
use netanvil_types::{
    ClientError, ConnectionUse, ExecutionError, ExecutionResult, Protocol, RequestContext,
    RequestExecutor, UdpMatching, UdpProtocolConfig,
};

use crate::channel::{Channel, Reply};
use crate::loss_tracker::{LossTracker, UdpPacketSource};
use crate::spec::UdpRequestSpec;

/// Initial capacity of the buffers datagrams are assembled in.
const SEND_BUFFER: usize = 2 * 1024;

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
    /// How long a request can count on getting its reply once there is no room
    /// for others: all sockets are taken, or the limit on requests in flight is
    /// almost reached.
    ///
    /// When another request needs room, the one that has waited longest for its
    /// reply fails with [`ClientError::GaveUp`] if a request sent this
    /// much later has been answered already: its reply is then most likely
    /// lost, but as nobody waited long enough to be sure, it is counted
    /// separately. While a target answers nothing at all, only one request at a
    /// time is given up, to notice when it comes back.
    ///
    /// A request that does not get a socket within twice this time fails with
    /// [`ClientError::PoolExhausted`].
    pub loss_timeout: Duration,
    /// Local address to send from.
    pub source_addr: Option<IpAddr>,
    /// Put the content of responses into the results. Costs a copy of each.
    pub keep_response_bodies: bool,
}

impl Default for UdpConfig {
    fn default() -> Self {
        Self {
            request_timeout: Protocol::Udp.facts().default_request_timeout,
            matching: UdpMatching::default(),
            max_sockets: DEFAULT_MAX_SOCKETS,
            loss_timeout: UdpProtocolConfig::default().loss_timeout,
            source_addr: None,
            keep_response_bodies: false,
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
    exclusive: UdpSockets,
    /// Sockets for raw datagrams nobody expects a reply to.
    outbound: PerTarget<UdpSocket>,
    channels: PerTarget<Channel>,
    send_buffers: BufferCache,
    receive_buffers: BufferCache,
}

/// Something shared by all requests to a target.
struct PerTarget<T>(RefCell<HashMap<SocketAddr, Rc<T>>>);

impl<T> PerTarget<T> {
    fn new() -> Self {
        Self(RefCell::default())
    }

    fn get_or_open(
        &self,
        target: SocketAddr,
        usable: impl Fn(&T) -> bool,
        open: impl FnOnce() -> Result<T, ExecutionError>,
    ) -> Result<Rc<T>, ExecutionError> {
        if let Some(existing) = self.0.borrow().get(&target).filter(|t| usable(t)) {
            return Ok(existing.clone());
        }
        let opened = Rc::new(open()?);
        self.0.borrow_mut().insert(target, opened.clone());
        Ok(opened)
    }

    fn get(&self, target: SocketAddr) -> Option<Rc<T>> {
        self.0.borrow().get(&target).cloned()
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
    attempt: &'a Attempt,
    seq: u64,
}

impl<'a> Datagram<'a> {
    fn new(tracker: &'a RefCell<LossTracker>, attempt: &'a Attempt) -> Self {
        let seq = tracker.borrow_mut().reserve();
        Self {
            tracker,
            attempt,
            seq,
        }
    }

    fn sent(&self) {
        self.tracker.borrow_mut().on_sent(self.seq, true);
    }

    fn answered(self) {
        self.tracker.borrow_mut().on_receive(self.seq);
        std::mem::forget(self);
    }

    /// The request stopped waiting although the reply may still come.
    fn given_up(&self) {
        self.tracker.borrow_mut().give_up_early(self.seq);
    }

    /// There will be no reply, however long one waits.
    fn lost(&self) {
        self.tracker.borrow_mut().give_up(self.seq);
    }

    /// No reply is expected, so there is nothing to give up on.
    fn sent_without_expectation(self) {
        self.tracker.borrow_mut().on_sent(self.seq, false);
        std::mem::forget(self);
    }
}

impl Drop for Datagram<'_> {
    fn drop(&mut self) {
        if self.attempt.wait().was_cut_short() {
            self.given_up();
        } else {
            self.lost();
        }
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
        let connect = ConnectOptions {
            source_addr: config.source_addr,
            ..Default::default()
        };
        Self {
            exclusive: UdpSockets::new(connect.clone(), config.max_sockets, config.loss_timeout),
            connect,
            tracker: Rc::new(RefCell::new(LossTracker::new())),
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
        Some(UdpPacketSource {
            tracker: self.tracker.clone(),
            surplus_replies: self.exclusive.surplus_replies().clone(),
        })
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
        let timeout = self.config.request_timeout;
        let receive = || {
            if let Some(channel) = self.channels.get(spec.target) {
                channel.receive_queued();
            }
        };
        attempt
            .run_and_receive(context, timeout, request, receive)
            .await
    }

    fn set_in_flight_limit(&self, limit: Option<usize>) {
        self.exclusive.reclaimer().set_in_flight_limit(limit);
    }

    fn in_flight_limit_reached(&self) {
        self.exclusive.in_flight_limit_reached();
    }

    fn connection_use(&self) -> Option<ConnectionUse> {
        Some(self.exclusive.connection_use())
    }

    fn update_targets(&self, targets: &Targets) {
        let current: HashSet<_> = targets.addrs().iter().copied().collect();
        let keep = |target: &SocketAddr| current.contains(target);
        self.exclusive.retain(keep);
        self.outbound.retain(keep);
        self.channels.retain(keep);
    }
}

impl UdpExecutor {
    fn open(&self, target: SocketAddr) -> Result<UdpSocket, ExecutionError> {
        self.connect.udp_socket(target).map_err(classify_connect)
    }

    async fn raw_exchange(
        &self,
        spec: &UdpRequestSpec,
        attempt: &Attempt,
    ) -> Result<(), ExecutionError> {
        let mut lease = self.exclusive.acquire(spec.target, attempt).await?;
        let ExclusiveSocket {
            socket, waiting, ..
        } = lease.conn();

        let datagram = Datagram::new(&self.tracker, attempt);
        self.send(socket, None, &spec.payload, attempt)
            .await
            .map_err(|e| classify_io("send", e))?;
        datagram.sent();

        let mut give_up = self.exclusive.reclaimer().sent(waiting);
        let received = {
            let receive = pin!(socket.recv(self.receive_buffers.take()));
            give_up.unless(receive, || {}).await.map_err(|after| {
                datagram.given_up();
                ClientError::GaveUp { after }
            })?
        };
        let BufResult(result, buf) = received;
        if let (Ok(len), true) = (&result, self.config.keep_response_bodies) {
            attempt.body(Bytes::copy_from_slice(&buf[..*len]));
        }
        self.receive_buffers.give(buf);
        let len = result.map_err(|e| {
            datagram.lost();
            classify_io("receive", e)
        })?;
        datagram.answered();
        give_up.answered();
        attempt.first_byte();
        attempt.received(len.min(spec.response_max_bytes) as u64);
        lease.release();
        self.exclusive.serve_waiting();
        Ok(())
    }

    async fn raw_send(
        &self,
        spec: &UdpRequestSpec,
        attempt: &Attempt,
    ) -> Result<(), ExecutionError> {
        let open = || self.open(spec.target);
        let socket = self.outbound.get_or_open(spec.target, |_| true, open)?;

        let datagram = Datagram::new(&self.tracker, attempt);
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
        let open = || {
            let socket = self.open(spec.target)?;
            let keep_bodies = self.config.keep_response_bodies;
            Ok(Channel::open(socket, self.tracker.clone(), keep_bodies))
        };
        let usable = |channel: &Channel| !channel.is_closed();
        let channel = self.channels.get_or_open(spec.target, usable, open)?;

        let datagram = Datagram::new(&self.tracker, attempt);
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
        let reclaimer = self.exclusive.reclaimer();
        let waiting = reclaimer.waiting(spec.target);
        let mut give_up = reclaimer.sent(&waiting);
        let reply = give_up
            .unless(pin!(expectation.reply()), || channel.receive_queued())
            .await
            .map_err(|after| {
                datagram.given_up();
                ClientError::GaveUp { after }
            })?;
        match reply {
            Reply::Received(len, body) => {
                if let Some(body) = body {
                    attempt.body(body);
                }
                give_up.answered();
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
        payload: &Bytes,
        attempt: &Attempt,
    ) -> io::Result<()> {
        let mut message = Message::new(self.send_buffers.take());
        if let Some(seq) = seq {
            message.copy(&seq.to_be_bytes());
        }
        message.push(payload);
        let BufResult(result, buf) = message.send_on(socket).await;
        self.send_buffers.give(buf);
        attempt.wrote(result? as u64);
        attempt.sent();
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
            payload: "ping".into(),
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
