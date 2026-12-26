//! Sockets for UDP requests that need one of their own.

use std::cell::Cell;
use std::io;
use std::net::SocketAddr;
use std::pin::pin;
use std::rc::Rc;
use std::time::Duration;

use compio::net::UdpSocket;
use netanvil_types::{ClientError, ConnectionUse, ExecutionError};

use crate::attempt::Attempt;
use crate::connect::{close_socket, ConnectOptions};
use crate::error::classify_connect;
use crate::health::{probe_datagram, SocketState};
use crate::pool::{Checkout, Closing, Lease, Pool, PoolConfig, Reusable};
use crate::ports::{is_recently_closed, note_closed};
use crate::reclaim::{Reclaimer, Waiting};
use crate::wait::Next;
use crate::within::{until, within};

/// Fits the usual limit of 1024 file descriptors on machines with a few cores.
pub const DEFAULT_MAX_SOCKETS: usize = 128;

/// How many ports to look at for one that was not in use recently. If sockets are
/// opened and closed so fast that nearly all were, that only costs time, so there
/// are fewer tries after each failure.
const PORT_TRIES: usize = 8;
const MIN_PORT_TRIES: usize = 2;

/// Largest datagram UDP can carry.
pub const MAX_DATAGRAM: usize = 65535;

/// A connected UDP socket for one request at a time.
pub struct ExclusiveSocket {
    pub socket: UdpSocket,
    port: u16,
    /// The requests to the same target that wait for a reply.
    pub waiting: Rc<Waiting>,
    surplus_replies: Rc<Cell<u64>>,
}

impl Reusable for ExclusiveSocket {
    fn is_reusable(&self) -> bool {
        // A queued datagram is a second reply to an earlier request.
        let state = probe_datagram(&self.socket);
        if state == SocketState::Readable {
            self.surplus_replies.set(self.surplus_replies.get() + 1);
        }
        state == SocketState::Quiet
    }

    fn close(self) -> Option<Closing> {
        note_closed(self.port);
        close_socket(self.socket)
    }
}

/// A limited number of UDP sockets, shared by requests to all targets.
///
/// When all are taken, requests that are unlikely to be answered have to give
/// theirs up, as decided by a [`Reclaimer`].
pub struct UdpSockets {
    connect: ConnectOptions,
    pool: Pool<SocketAddr, ExclusiveSocket>,
    reclaimer: Reclaimer,
    loss_timeout: Duration,
    surplus_replies: Rc<Cell<u64>>,
    port_tries: Cell<usize>,
}

impl UdpSockets {
    /// `max_sockets` is the limit over all targets; 0 = unlimited.
    /// [`socket_budget`](crate::socket_budget) is what this machine allows.
    ///
    /// `loss_timeout` is how long a request can count on getting a reply once
    /// there is no room for others. A request that does not get a socket within
    /// twice this time fails with [`ClientError::PoolExhausted`].
    pub fn new(connect: ConnectOptions, max_sockets: usize, loss_timeout: Duration) -> Self {
        Self {
            connect,
            pool: Pool::new(PoolConfig {
                max_connections: 0,
                max_total: max_sockets,
                idle_timeout: None,
            }),
            reclaimer: Reclaimer::new(loss_timeout),
            loss_timeout,
            surplus_replies: Rc::default(),
            port_tries: Cell::new(PORT_TRIES),
        }
    }

    /// Counts the replies that were found on a socket whose request had been
    /// answered already. A duplicate that arrives while the next request waits
    /// is taken for the reply to that one. Its real reply is then the one that
    /// is found, or if that is lost, nobody will know. So there can be more
    /// hidden losses than this counts.
    pub fn surplus_replies(&self) -> &Rc<Cell<u64>> {
        &self.surplus_replies
    }

    /// Decides which requests have to give up. Requests that share a socket
    /// can take part as well.
    pub fn reclaimer(&self) -> &Reclaimer {
        &self.reclaimer
    }

    /// Get a socket that no other request uses, waiting for one if necessary.
    ///
    /// Fails with [`ClientError::PoolExhausted`] if that took so long that a
    /// reply is not to be expected before the request times out, or if so many
    /// requests have piled up behind lost ones that the target could not cope
    /// with all of them at once.
    pub async fn acquire(
        &self,
        target: SocketAddr,
        attempt: &Attempt,
    ) -> Result<Lease<SocketAddr, ExclusiveSocket>, ExecutionError> {
        let vacancy = match self.checkout(target, attempt).await? {
            Checkout::Reused(lease) => return Ok(lease),
            Checkout::Vacant(vacancy) => vacancy,
        };
        let (socket, port) = self.open(target).map_err(classify_connect)?;
        Ok(vacancy.fill(ExclusiveSocket {
            socket,
            port,
            waiting: self.reclaimer.waiting(target),
            surplus_replies: self.surplus_replies.clone(),
        }))
    }

    /// A new socket. If another one with the same port was closed recently, a late
    /// reply to that would be taken for the reply to the next request on this.
    fn open(&self, target: SocketAddr) -> io::Result<(UdpSocket, u16)> {
        let open = || -> io::Result<_> {
            let socket = self.connect.udp_socket(target)?;
            let port = socket.local_addr()?.port();
            Ok((socket, port))
        };
        let mut found = open()?;
        if !is_recently_closed(found.1) {
            return Ok(found);
        }
        // The kernel would offer them again if they were closed at once.
        let tries = self.port_tries.get();
        let mut rejected = Vec::with_capacity(tries);
        for _ in 1..tries {
            // Without another port or file, the first one has to do.
            let Ok(other) = open() else { break };
            rejected.push(std::mem::replace(&mut found, other));
            if !is_recently_closed(found.1) {
                self.port_tries.set(PORT_TRIES.min(2 * tries));
                return Ok(found);
            }
        }
        self.port_tries.set(MIN_PORT_TRIES.max(tries / 2));
        Ok(found)
    }

    /// How many there are, and how many requests wait for one.
    pub fn connection_use(&self) -> ConnectionUse {
        ConnectionUse {
            // An option can have set the only limit as well.
            at_file_limit: false,
            ..self.pool.connection_use()
        }
    }

    /// A reply arrived, so it may be clear by now that others will not. Give
    /// their sockets to the requests that wait for one.
    pub fn serve_waiting(&self) {
        self.reclaimer.reclaim(self.pool.waiting());
    }

    /// A request was not sent because too many wait for a reply. If all of those
    /// are lost, nothing else happens that would make them give up.
    pub fn in_flight_limit_reached(&self) {
        let needed = self.reclaimer.excess().max(self.pool.waiting()).max(1);
        self.reclaimer.reclaim(needed);
    }

    /// Close the sockets for all targets but those that `keep` selects, once
    /// they are not in use any more.
    pub fn retain(&self, keep: impl Fn(&SocketAddr) -> bool) {
        self.pool.retire(&keep);
        self.reclaimer.retain(&keep);
        self.serve_waiting();
    }

    async fn checkout(
        &self,
        target: SocketAddr,
        attempt: &Attempt,
    ) -> Result<Checkout<SocketAddr, ExclusiveSocket>, ExecutionError> {
        if let Some(checkout) = self.pool.try_acquire(&target).await {
            return Ok(checkout);
        }
        let limit = self.pool.exhausted_limit(&target);
        let start = netanvil_clock::now();
        let requests = self.reclaimer.waiting(target);
        let wait = attempt.wait();
        let next = wait.begins(limit, &requests.replies);
        let mut acquire = pin!(self.pool.acquire(&target));
        if next == Next::Newest {
            self.pool.serve_newest_next(&target);
        }
        let mut waiting = self.pool.waiting() + 1;
        // Replies free sockets while they arrive. In case none do, look again
        // after a while, but only once: each of many queued requests does.
        for is_last in [false, true] {
            self.reclaimer.reclaim(waiting);
            let checkout = if is_last {
                let left = (2 * self.loss_timeout).saturating_sub(netanvil_clock::since(start));
                within(left, acquire.as_mut()).await
            } else {
                until(self.loss_timeout, acquire.as_mut()).await.ok()
            };
            if let Some(checkout) = checkout {
                wait.left();
                if wait.can_be_answered(&requests.replies) && !requests.turns_away(start) {
                    if requests
                        .replies
                        .selects_sample(wait.timeout(), netanvil_clock::now())
                    {
                        self.pool.serve_newest_next(&target);
                    }
                    return Ok(checkout);
                }
                checkout.pass_on();
                break;
            }
            waiting = self.pool.waiting();
        }
        Err(ClientError::PoolExhausted { limit }.into())
    }
}

#[cfg(test)]
mod tests {
    use netanvil_clock::{blocking, sim};
    use std::io::Write;

    use compio::io::AsyncRead;

    use super::*;

    #[test]
    fn new_sockets_avoid_ports_that_were_closed_recently() {
        sim::run(async {
            for port in (1..=u16::MAX).step_by(2) {
                note_closed(port);
            }
            let sockets = UdpSockets::new(Default::default(), 0, Duration::from_secs(1));
            // As after failures. It has to search longer again now.
            sockets.port_tries.set(MIN_PORT_TRIES);
            let open = |_| sockets.open("127.0.0.1:9".parse().unwrap()).unwrap();
            let opened: Vec<_> = (0..200).map(open).collect();
            // Half of them if it did not look.
            let avoided = opened.iter().filter(|(_, port)| port % 2 == 1).count();
            assert!(avoided < 30, "{avoided}");
        });
    }

    /// It would be free after another while, if the time were not over.
    #[test]
    fn the_second_look_for_a_socket_does_not_start_the_time_again() {
        sim::run(async {
            let loss_timeout = Duration::from_millis(500);
            let sockets = Rc::new(UdpSockets::new(Default::default(), 1, loss_timeout));
            let target = "127.0.0.1:9".parse().unwrap();
            let attempt = Attempt::start();
            let lease = sockets.acquire(target, &attempt).await.unwrap();
            let attempt = Attempt::start();
            attempt.wait().set_timeout(Duration::from_secs(60));
            let mut second = pin!(sockets.acquire(target, &attempt));
            assert!(futures::poll!(second.as_mut()).is_pending());
            blocking::sleep(2 * loss_timeout);
            let release = compio::runtime::spawn(async move {
                netanvil_clock::sleep(loss_timeout).await;
                lease.release();
            });
            assert!(second.await.is_err());
            release.await.unwrap();
        });
    }

    /// The socket is free when this thread looks at the clock again, for the last time. But
    /// whoever has it only hears in the next turn of the event loop that it has its reply.
    #[test]
    fn a_socket_counts_if_the_reply_that_frees_it_is_noticed_late() {
        sim::run(async {
            let loss_timeout = Duration::from_millis(50);
            let sockets = Rc::new(UdpSockets::new(Default::default(), 1, loss_timeout));
            let target = "127.0.0.1:9".parse().unwrap();
            // Each time, the choice could be right by accident.
            for _ in 0..10 {
                let attempt = Attempt::start();
                let lease = sockets.acquire(target, &attempt).await.unwrap();
                let (socket, mut server) = std::os::unix::net::UnixStream::pair().unwrap();
                let mut socket = compio::net::UnixStream::from_std(socket).unwrap();
                let first = compio::runtime::spawn(async move {
                    let reply = socket.read(Vec::with_capacity(1)).await;
                    assert_eq!(reply.0.unwrap(), 1);
                    lease.release();
                });
                let attempt = Attempt::start();
                attempt.wait().set_timeout(Duration::from_secs(60));
                let mut second = pin!(sockets.acquire(target, &attempt));
                assert!(futures::poll!(second.as_mut()).is_pending());
                netanvil_clock::sleep(loss_timeout + Duration::from_millis(5)).await;
                // The first look is over.
                assert!(futures::poll!(second.as_mut()).is_pending());
                server.write_all(b"r").unwrap();
                blocking::sleep(loss_timeout);
                let second = second.await;
                assert!(second.is_ok(), "{:?}", second.err());
                first.await.unwrap();
            }
        });
    }

    /// It is free when this thread looks at the clock again, for the last time.
    #[test]
    fn a_socket_in_time_counts_even_if_it_is_noticed_late() {
        sim::run(async {
            let loss_timeout = Duration::from_millis(50);
            let sockets = Rc::new(UdpSockets::new(Default::default(), 1, loss_timeout));
            let target = "127.0.0.1:9".parse().unwrap();
            // Each time, the choice could be right by accident.
            for _ in 0..10 {
                let attempt = Attempt::start();
                let lease = sockets.acquire(target, &attempt).await.unwrap();
                let attempt = Attempt::start();
                attempt.wait().set_timeout(Duration::from_secs(60));
                let mut second = pin!(sockets.acquire(target, &attempt));
                assert!(futures::poll!(second.as_mut()).is_pending());
                netanvil_clock::sleep(loss_timeout + Duration::from_millis(5)).await;
                // The first look is over.
                assert!(futures::poll!(second.as_mut()).is_pending());
                lease.release();
                blocking::sleep(loss_timeout);
                // The event loop hands out that the time is over.
                netanvil_clock::sleep(Duration::from_millis(1)).await;
                let second = second.await;
                assert!(second.is_ok(), "{:?}", second.err());
            }
        });
    }

    #[test]
    fn a_closed_socket_is_noted() {
        sim::run(async {
            let sockets = UdpSockets::new(Default::default(), 0, Duration::from_secs(1));
            let target = "127.0.0.1:9".parse().unwrap();
            let attempt = Attempt::start();
            let mut lease = sockets.acquire(target, &attempt).await.unwrap();
            let port = lease.conn().socket.local_addr().unwrap().port();
            drop(lease);
            assert!(is_recently_closed(port));
        });
    }
}
