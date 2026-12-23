//! Keeps watch over the threads of a test.

use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use netanvil_types::{NetAnvilError, Result};

use crate::handle::{ThreadEvent, ThreadExit};

/// Time that threads get to exit beyond the drain timeout. Workers enforce the
/// drain timeout themselves, so exceeding this means that one is stuck.
const EXIT_GRACE: Duration = Duration::from_secs(5);

pub(crate) struct Threads {
    /// Reports when a worker or the timer thread ends.
    events: flume::Receiver<ThreadEvent>,
    /// Those that have not ended yet.
    running: usize,
    /// Time they get to exit beyond the drain timeout.
    exit_grace: Duration,
    /// When to stop waiting for them. Set once they were told to end.
    give_up_at: Option<Instant>,
}

impl Threads {
    pub fn new(events: flume::Receiver<ThreadEvent>, count: usize) -> Self {
        Self {
            events,
            running: count,
            exit_grace: EXIT_GRACE,
            give_up_at: None,
        }
    }

    /// Give the threads this much longer to exit, because a single step of a
    /// worker may take that long.
    pub fn extend_exit_grace(&mut self, by: Duration) {
        self.exit_grace = EXIT_GRACE + by;
    }

    /// Those that have not ended yet.
    pub fn running(&self) -> usize {
        self.running
    }

    /// Sleep until `deadline`, or fail as soon as a thread does.
    pub fn sleep_until(&mut self, deadline: Instant) -> Result<()> {
        while let Some(exit) = self.next_exit(deadline) {
            exit_result(&exit)?;
        }
        // Returns early if all threads have ended.
        std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
        Ok(())
    }

    /// Wait until all threads have ended, which can take them `drain_timeout`,
    /// or should have. Those that are still [running](Self::running) then are
    /// stuck.
    pub fn await_end(&mut self, drain_timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + drain_timeout + self.exit_grace;
        self.give_up_at = Some(deadline);
        while self.running > 0 {
            let Some(exit) = self.next_exit(deadline) else {
                break;
            };
            exit_result(&exit)?;
        }
        Ok(())
    }

    /// Wait for the threads after they were told to abort. Further failures are
    /// most likely consequences of the first.
    pub fn await_abort(&mut self) {
        let deadline = self
            .give_up_at
            .unwrap_or_else(|| Instant::now() + self.exit_grace);
        while self.running > 0 && self.next_exit(deadline).is_some() {}
    }

    /// The next thread that ends before `deadline`, however it ended.
    fn next_exit(&mut self, deadline: Instant) -> Option<ThreadExit> {
        loop {
            match self.events.recv_deadline(deadline) {
                Ok(ThreadEvent::WorkerReady) => {}
                Ok(ThreadEvent::Exited(exit)) => {
                    self.running = self.running.saturating_sub(1);
                    return Some(exit);
                }
                Err(_) => return None,
            }
        }
    }

    /// Join the threads if all have ended. One that is stuck is left behind: it
    /// owns everything it uses, and waiting for it would block forever.
    pub fn join<'a>(&self, handles: impl Iterator<Item = &'a mut Option<JoinHandle<()>>>) {
        if self.running > 0 {
            tracing::error!(count = self.running, "leaving stuck threads behind");
            // Dropping the handles keeps track of them.
            return;
        }
        for thread in handles {
            if let Some(handle) = thread.take() {
                // Panics were already reported as events.
                let _ = handle.join();
            }
        }
    }
}

fn exit_result(exit: &ThreadExit) -> Result<()> {
    match exit.error {
        Some(_) => Err(NetAnvilError::Engine(exit.describe())),
        None => Ok(()),
    }
}
