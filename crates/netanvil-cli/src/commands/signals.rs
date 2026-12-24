use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::Context;
use tokio::signal::unix::{signal, Signal, SignalKind};

use crate::output::{self, OutputFormat};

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
        default_actions();
    }
}

fn default_actions() {
    for signal in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: the default action runs no code of this program. Tokio
        // does not need its handler, as nothing waits for signals any more.
        unsafe { libc::signal(signal, libc::SIG_DFL) };
    }
}

/// Lets signals end a local test the way they end that of a leader: the first one
/// stops the load, so that there is a result, and the second one does not wait for
/// that. It needs no help from the thread that runs the test, which may be busy
/// with loading a plugin.
pub struct Interrupts(Arc<Mutex<Interruptible>>);

struct Interruptible {
    phase: Phase,
    /// The test was stopped by a signal, and not only made to wait less.
    was_stopped: bool,
}

enum Phase {
    /// No request was sent, so there is nothing to wait for.
    Loading,
    /// The function stops the load.
    Running(Box<dyn Fn() + Send>),
    /// Only requests in flight are missing.
    Draining,
    /// The result is known. Nothing may be written to stdout any more but that.
    Over,
}

impl Interrupts {
    /// Handle signals from now on.
    pub fn start(output: OutputFormat) -> anyhow::Result<Self> {
        let shared = Arc::new(Mutex::new(Interruptible {
            phase: Phase::Loading,
            was_stopped: false,
        }));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("cannot wait for signals")?;
        let mut signals = runtime.block_on(async { Signals::new() })?;
        let test = shared.clone();
        std::thread::Builder::new()
            .name("netanvil-signals".into())
            .spawn(move || {
                runtime.block_on(async {
                    signals.next().await;
                    interrupt(&test, output);
                    signals.next().await;
                    let test = lock(&test);
                    if !matches!(test.phase, Phase::Over) {
                        leave(
                            "interrupted; the test ended at once, without a result",
                            output,
                        );
                    }
                })
            })
            .context("cannot wait for signals")?;
        Ok(Self(shared))
    }

    /// The test is about to run. `stop` stops its load.
    pub fn test_starts(&self, stop: impl Fn() + Send + 'static) {
        lock(&self.0).phase = Phase::Running(Box::new(stop));
    }

    /// To be called when the test sends no more requests.
    pub fn on_drain(&self) -> impl FnOnce() + Send + 'static {
        let test = self.0.clone();
        move || lock(&test).phase = Phase::Draining
    }

    /// The test is over. From now on, signals end this program as usual, so that
    /// they can interrupt a write that blocks. Returns whether one has stopped the
    /// test.
    pub fn end(self) -> bool {
        // If the program is being left, this waits forever.
        let mut test = lock(&self.0);
        test.phase = Phase::Over;
        default_actions();
        test.was_stopped
    }
}

fn lock(test: &Mutex<Interruptible>) -> MutexGuard<'_, Interruptible> {
    test.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The first signal.
fn interrupt(test: &Mutex<Interruptible>, output: OutputFormat) {
    let mut test = lock(test);
    match &test.phase {
        Phase::Loading => leave("the test was stopped by a signal before it started", output),
        Phase::Running(stop) => {
            stop();
            test.was_stopped = true;
            tracing::warn!(
                "stopping the test, waiting for its last requests; to leave at once without a \
                 result, interrupt this again"
            );
        }
        Phase::Draining => tracing::warn!(
            "the test is over, waiting for its last requests; to leave at once without a \
             result, interrupt this again"
        ),
        Phase::Over => {}
    }
}

/// End the program without the threads that run the test.
fn leave(error: &str, output: OutputFormat) -> ! {
    output::note(format_args!("Error: {error}\n"));
    output.failure(error);
    // SAFETY: always safe to call. Everything that was written is flushed. An
    // ordinary exit would take apart what the other threads are still using.
    unsafe { libc::_exit(1) }
}
