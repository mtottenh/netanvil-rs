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
    /// When to stop waiting for them. Set once they were told to end.
    give_up_at: Option<Instant>,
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
            give_up_at: None,
        }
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

    /// Wait until all threads have ended, which can take them `drain_timeout`.
    /// Less if `is_abort` says for a command that it has told them to abort.
    pub fn await_end<T>(
        &mut self,
        drain_timeout: Duration,
        mut commands: Option<&flume::Receiver<T>>,
        mut is_abort: impl FnMut(T) -> bool,
    ) -> Result<()> {
        let mut deadline = Instant::now() + drain_timeout + EXIT_GRACE;
        self.give_up_at = Some(deadline);
        while self.running > 0 {
            match self.wait(deadline, commands) {
                Wake::Exited(exit) => exit_result(&exit)?,
                Wake::Command(Ok(command)) => {
                    if is_abort(command) {
                        deadline = deadline.min(Instant::now() + EXIT_GRACE);
                        self.give_up_at = Some(deadline);
                    }
                }
                Wake::Command(Err(_)) => commands = None,
                Wake::Timeout => {
                    return Err(NetAnvilError::Engine(format!(
                        "{} threads did not stop in time, maybe because a plugin call does not return",
                        self.running
                    )));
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
            .unwrap_or_else(|| Instant::now() + EXIT_GRACE);
        let commands = None::<&flume::Receiver<()>>;
        while self.running > 0 && matches!(self.wait(deadline, commands), Wake::Exited(_)) {}
    }

    /// Join the threads if all have ended. One that is stuck is left behind: it
    /// owns everything it uses, and waiting for it would block forever.
    pub fn join<'a>(&self, handles: impl Iterator<Item = &'a mut Option<JoinHandle<()>>>) {
        if self.running > 0 {
            tracing::error!(count = self.running, "leaving stuck threads behind");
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
