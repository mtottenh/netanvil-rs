use anyhow::Context;
use tokio::signal::unix::{signal, Signal, SignalKind};

/// What asks this program to end: Ctrl-C and `kill`.
pub struct Signals([Signal; 2]);

impl Signals {
    pub fn new() -> anyhow::Result<Self> {
        let of = |kind| signal(kind).context("cannot wait for signals");
        Ok(Self([
            of(SignalKind::interrupt())?,
            of(SignalKind::terminate())?,
        ]))
    }

    pub async fn next(&mut self) {
        let [interrupt, terminate] = &mut self.0;
        tokio::select! {
            _ = interrupt.recv() => {},
            _ = terminate.recv() => {},
        }
    }

    /// Lets signals end this program again. Tokio keeps its handlers for good,
    /// so without this, nobody could interrupt a write that blocks.
    pub fn stop(self) {
        for signal in [libc::SIGINT, libc::SIGTERM] {
            // SAFETY: the default action runs no code of this program. Tokio
            // does not need its handler, as nothing waits for signals any more.
            unsafe { libc::signal(signal, libc::SIG_DFL) };
        }
    }
}
