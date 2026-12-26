//! The clock of the agent.

use std::time::Instant;

/// What time it is, for everything that the agent measures or waits for.
///
/// The agent waits with the timers of tokio, so it also reads the clock of
/// tokio: a test that pauses that clock moves both. Otherwise, and outside a
/// runtime, this is `Instant::now()`.
pub(crate) fn now() -> Instant {
    tokio::time::Instant::now().into_std()
}
