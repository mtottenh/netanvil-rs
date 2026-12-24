//! Full-screen view of a running load test for the terminal.
//!
//! What it shows comes in as [`netanvil_proto::live::Snapshot`]s and lines of a log,
//! from wherever the test runs. What somebody asks for with a key goes out as a
//! [`Command`]. So nothing here knows about the engine or the network.

pub mod app;
mod findings;
mod fmt;
pub mod model;
pub mod view;

pub use app::{Action, App, Command, Key};
pub use view::Look;
