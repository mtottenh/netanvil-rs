//! Keeps watch over the threads of a test.

use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use netanvil_types::{NetAnvilError, Result};

use crate::handle::{ThreadEvent, ThreadExit};

/// Time that threads get to exit beyond the drain timeout. Workers enforce the
/// drain timeout themselves, so exceeding this means that one is stuck.
const EXIT_GRACE: Duration = Duration::from_secs(5);

pub(crate) struct Threads {
    /// Reports when a worker or the timer thread ends. `None` if nobody is left
    /// who could.
    events: Option<flume::Receiver<ThreadEvent>>,
    /// Those that have not ended yet.
    running: usize,
    /// Time they get to exit beyond the drain timeout.
    exit_grace: Duration,
    /// When to stop waiting for them. Set once they were told to end.
    give_up_at: Option<Instant>,
    /// When to tell the user that they have not aborted yet.
    notice_at: Option<Instant>,
}

/// What `Threads::wait` has waited for.
enum Wake<T> {
    Exited(ThreadExit),
    /// Or an error if there cannot be any more.
    Command(std::result::Result<T, flume::RecvError>),
    Timeout,
}

impl Threads {
    pub fn new(events: flume::Receiver<ThreadEvent>, count: usize) -> Self {
        Self {
            events: Some(events),
            running: count,
            exit_grace: EXIT_GRACE,
            give_up_at: None,
            notice_at: None,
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

    /// Sleep until `deadline`, or fail as soon as a thread does. Returns early
    /// with a command if there is one, and with an error if there cannot be any
    /// more.
    pub fn sleep_until<T>(
        &mut self,
        deadline: Instant,
        commands: Option<&flume::Receiver<T>>,
    ) -> Result<Option<std::result::Result<T, flume::RecvError>>> {
        loop {
            match self.wait(deadline, commands) {
                Wake::Command(command) => return Ok(Some(command)),
                Wake::Exited(exit) => exit_result(&exit)?,
                Wake::Timeout => return Ok(None),
            }
        }
    }

    fn wait<T>(&mut self, deadline: Instant, commands: Option<&flume::Receiver<T>>) -> Wake<T> {
        enum Message<T> {
            Event(std::result::Result<ThreadEvent, flume::RecvError>),
            Command(std::result::Result<T, flume::RecvError>),
        }
        loop {
            if self.events.is_none() && commands.is_none() {
                std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
                return Wake::Timeout;
            }
            let mut selector = flume::Selector::new();
            if let Some(events) = &self.events {
                selector = selector.recv(events, Message::Event);
            }
            if let Some(commands) = commands {
                selector = selector.recv(commands, Message::Command);
            }
            match selector.wait_deadline(deadline) {
                Ok(Message::Command(command)) => return Wake::Command(command),
                Ok(Message::Event(Ok(ThreadEvent::Ready))) => {}
                Ok(Message::Event(Ok(ThreadEvent::Exited(exit)))) => {
                    self.running = self.running.saturating_sub(1);
                    return Wake::Exited(exit);
                }
                Ok(Message::Event(Err(_))) => self.events = None,
                Err(flume::select::SelectError::Timeout) => return Wake::Timeout,
            }
        }
    }

    /// The threads were told to end, which can take them `drain_timeout`.
    pub fn expect_end(&mut self, drain_timeout: Duration) {
        self.give_up_at = Some(Instant::now() + drain_timeout + self.exit_grace);
    }

    /// After [`expect_end`](Self::expect_end), wait until all threads have ended,
    /// or should have. Those that are still [running](Self::running) then are
    /// stuck. The time is up earlier if `is_abort` says for a command that it has
    /// told them to abort. Returns at `pause` if they are not finished by then, to
    /// be called again.
    pub fn await_end<T>(
        &mut self,
        pause: Option<Instant>,
        mut commands: Option<&flume::Receiver<T>>,
        mut is_abort: impl FnMut(T) -> bool,
    ) -> Result<()> {
        while self.running > 0 {
            let give_up_at = self.give_up_at.unwrap_or_else(Instant::now);
            let times = [self.notice_at, pause];
            let until = times.into_iter().flatten().fold(give_up_at, Instant::min);
            match self.wait(until, commands) {
                Wake::Exited(exit) => exit_result(&exit)?,
                Wake::Command(Ok(command)) => {
                    if is_abort(command) {
                        self.give_up_at = Some(give_up_at.min(Instant::now() + self.exit_grace));
                        // Say so if threads do not abort soon. Nobody else tells
                        // the user why the test goes on.
                        self.notice_at = Some(Instant::now() + Duration::from_secs(1));
                    }
                }
                Wake::Command(Err(_)) => commands = None,
                Wake::Timeout if until == give_up_at || Some(until) == pause => break,
                Wake::Timeout => {
                    self.notice_at = None;
                    let left = give_up_at.saturating_duration_since(Instant::now());
                    tracing::warn!(
                        count = self.running,
                        "threads have not stopped yet, probably because of a plugin; \
                         waiting for up to {} seconds more",
                        left.as_secs_f64().ceil()
                    );
                }
            }
        }
        Ok(())
    }

    /// Wait for the threads after they were told to abort. Further failures are
    /// most likely consequences of the first.
    pub fn await_abort(&mut self) {
        let deadline = self
            .give_up_at
            .unwrap_or_else(|| Instant::now() + self.exit_grace);
        let commands = None::<&flume::Receiver<()>>;
        while self.running > 0 && matches!(self.wait(deadline, commands), Wake::Exited(_)) {}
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
