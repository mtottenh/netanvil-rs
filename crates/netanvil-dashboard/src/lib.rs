//! Full-screen view of a running load test for the terminal.
//!
//! What it shows comes in as [`netanvil_proto::watch::Snapshot`]s and lines of a log,
//! from wherever the test runs. What somebody asks for with a key goes out as a
//! [`Command`]. So nothing here knows about the engine or the network.

pub mod app;
mod findings;
mod fmt;
mod keys;
pub mod model;
mod paint;
mod run;
mod signals;
mod terminal;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod view;

pub use app::{Action, App, Command, Key};
pub use run::{CtrlC, Dashboard, Setup, Source};
pub use signals::{interrupt_others, received};
pub use terminal::{is_gone, is_shown, restore, wait_until_gone, PATIENCE};
pub use view::Look;

/// Why the view cannot be shown here, if that is so. Changes nothing.
pub fn can_be_shown() -> Result<(), String> {
    terminal::Terminal::open().map(drop)
}

/// Open the files that the view needs if it can be shown, for whoever counts how many this
/// process has.
pub fn open_files() {
    if can_be_shown().is_ok() {
        // If that fails, so does the view.
        let _ = signals::Wakes::new();
    }
}
