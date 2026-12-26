//! HTTP control API for netanvil-rs load testing.
//!
//! [`control`] has what a running test answers to: changes of the rate, targets
//! and headers, signals, stop, and live metrics. A test on the command line
//! serves it with [`ControlServer`], an agent (`netanvil-agent`) for whatever
//! test it runs, next to routes of its own.
//!
//! [`observe`] looks at the threads of a test, for a dashboard on the same machine
//! or behind an agent.

pub mod control;
pub mod observe;
mod result;
pub mod server;
pub mod state;

pub use control::Commands;
pub use result::{document, node_result};
pub use server::{route_list, ControlServer, TestSide};
pub use state::SharedState;
