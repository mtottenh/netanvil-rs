//! Shared connection layer for the protocol executors. HTTP has a pool of its
//! own, because HTTP/2 connections are shared, but follows the same policy.
//!
//! Everything here is per-core and `!Send`: state is shared between the tasks
//! of one compio runtime through `Rc`, and no `RefCell` borrow is held across
//! an await point.
//!
//! - [`Pool`] -- keyed connection pool whose slots are released by a guard on
//!   every path, including timeouts and cancelled tasks.
//! - [`ConnectOptions`] -- TCP and UDP socket setup.
//! - [`connection_budget`] -- how many connections a worker may open.
//! - [`ReusePolicy`] -- which connections may carry another request.
//! - [`ConnectionWait`] -- which requests got their connection too late to be
//!   sent.
//! - [`UdpSockets`] -- UDP sockets, and who gives up when there are too few.
//! - [`Message`] -- what to send, without copying large payloads.
//! - [`StreamReader`] -- buffered reads for framed protocols.
//! - [`Metered`] -- counts what is written to and read from a connection.
//! - [`within`] -- a time limit that does not lose what is done in time.
//! - [`Attempt`] -- turns one request's progress into an `ExecutionResult`.
//! - [`classify_connect`] / [`classify_io`] -- one mapping from OS errors to
//!   `ExecutionError`.
//! - [`fast_open_outcome`] / [`classify_fast_open`] -- what became of a
//!   connection opened with TCP Fast Open.

// What time it is and every wait come from netanvil-clock, so that tests can put
// the threads of this crate on a simulated clock. clippy.toml lists the calls.
#![cfg_attr(not(test), deny(clippy::disallowed_methods))]

mod attempt;
mod buffer;
mod connect;
mod descriptors;
mod error;
mod fast_open;
mod health;
mod message;
mod metered;
mod oneshot;
mod pool;
mod ports;
mod probe;
mod reader;
mod reclaim;
mod reply_times;
mod reuse;
mod udp;
mod wait;
mod within;

pub use attempt::{Attempt, REPLY_STALLED};
pub use buffer::BufferCache;
pub use connect::{close_socket, connect, ConnectOptions};
pub use descriptors::{
    connection_budget, descriptor_limit, raise_descriptor_limit, socket_budget, MAX_SOCKETS,
};
pub use error::{classify_connect, classify_io, invalid_request};
pub use fast_open::{classify_fast_open, fast_open_outcome, was_never_open, write_opening};
pub use health::{probe, SocketState};
pub use message::Message;
pub use metered::Metered;
pub use oneshot::{oneshot, Receiver, Sender};
pub use pool::{Checkout, Closing, Key, Lease, Pool, PoolConfig, Reusable, Vacancy};
pub use reader::{find, StreamReader};
pub use reclaim::{GiveUp, Reclaimer, Waiting};
pub use reply_times::ReplyTimes;
pub use reuse::{ReusePolicy, Uses};
pub use udp::{ExclusiveSocket, UdpSockets, DEFAULT_MAX_SOCKETS, MAX_DATAGRAM};
pub use wait::{ConnectionWait, Next};
pub use within::{take_turn, within, MAX_TURNS, QUIET_TURNS};
