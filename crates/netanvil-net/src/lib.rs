//! Shared connection layer for the non-HTTP protocol executors.
//!
//! Everything here is per-core and `!Send`: state is shared between the tasks
//! of one compio runtime through `Rc`, and no `RefCell` borrow is held across
//! an await point.
//!
//! - [`Pool`] -- keyed connection pool whose slots are released by a guard on
//!   every path, including timeouts and cancelled tasks.
//! - [`ConnectOptions`] -- TCP and UDP socket setup.
//! - [`connection_budget`] -- how many connections a worker may open.
//! - [`StreamReader`] -- buffered reads for framed protocols.
//! - [`Attempt`] -- turns one request's progress into an `ExecutionResult`.
//! - [`classify_connect`] / [`classify_io`] -- one mapping from OS errors to
//!   `ExecutionError`.

mod attempt;
mod buffer;
mod connect;
mod descriptors;
mod error;
mod health;
mod oneshot;
mod pool;
mod reader;

pub use attempt::{Attempt, REPLY_STALLED};
pub use buffer::BufferCache;
pub use connect::ConnectOptions;
pub use descriptors::{connection_budget, raise_descriptor_limit, socket_budget};
pub use error::{classify_connect, classify_io, invalid_request};
pub use health::{probe, SocketState};
pub use oneshot::{oneshot, Receiver, Sender};
pub use pool::{Checkout, Key, Lease, Pool, PoolConfig, Reusable, Vacancy};
pub use reader::StreamReader;
