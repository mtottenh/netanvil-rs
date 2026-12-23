//! Sockets for UDP requests that need one of their own.

use std::cell::Cell;
use std::net::SocketAddr;
use std::pin::pin;
use std::rc::Rc;
use std::time::{Duration, Instant};

use compio::net::UdpSocket;
use compio::time::timeout_at;
use netanvil_types::{ClientError, ExecutionError};

use crate::attempt::Attempt;
use crate::connect::{close_socket, ConnectOptions};
use crate::error::classify_connect;
use crate::health::{probe_datagram, SocketState};
use crate::pool::{Checkout, Closing, Lease, Pool, PoolConfig, Reusable};
use crate::reclaim::{Reclaimer, Waiting};

/// Fits the usual limit of 1024 file descriptors on machines with a few cores.
pub const DEFAULT_MAX_SOCKETS: usize = 128;

/// A connected UDP socket for one request at a time.
pub struct ExclusiveSocket {
    pub socket: UdpSocket,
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
        let socket = self.connect.udp_socket(target);
        Ok(vacancy.fill(ExclusiveSocket {
            socket: socket.map_err(classify_connect)?,
            waiting: self.reclaimer.waiting(target),
            surplus_replies: self.surplus_replies.clone(),
        }))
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
        attempt.queued(limit);
        let start = Instant::now();
        let requests = self.reclaimer.waiting(target);
        let goes_first = requests.gets_more_time(attempt.timeout(), start);
        let mut acquire = pin!(async {
            match goes_first {
                true => self.pool.acquire_first(&target).await,
                false => self.pool.acquire(&target).await,
            }
        });
        let mut waiting = self.pool.waiting() + 1;
        // Replies free sockets while they arrive. In case none do, look again
        // after a while, but only once: each of many queued requests does.
        for patience in [1, 2] {
            self.reclaimer.reclaim(waiting);
            let until = start + patience * self.loss_timeout;
            if let Ok(checkout) = timeout_at(until, acquire.as_mut()).await {
                attempt.dequeued();
                if attempt.can_be_answered(&requests) && !requests.turns_away(start) {
                    return Ok(checkout);
                }
                if let Checkout::Reused(lease) = checkout {
                    lease.release();
                }
                break;
            }
            waiting = self.pool.waiting();
        }
        Err(ClientError::PoolExhausted { limit }.into())
    }
}
