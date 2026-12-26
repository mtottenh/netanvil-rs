use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileTypeExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Context;
use tokio::signal::unix::{Signal, SignalKind};

use crate::output::{note, OutputFormat};
use crate::stderr;

/// How long a test may take to end after the second signal.
const PATIENCE: Duration = Duration::from_secs(2);

/// Signals this soon after the first one are the same. Some programs, such as
/// `timeout`, send theirs to a process and then to its group.
const SAME: Duration = Duration::from_millis(200);

/// How long the last words may take, and whoever reads them. Nobody may do that.
const LAST_WORDS: Duration = Duration::from_millis(500);

/// The first signal that arrived since this program handles them, or 0.
static RECEIVED: AtomicI32 = AtomicI32::new(0);

/// Whether this program is ending, and what signals do is settled.
static IS_ENDING: Mutex<bool> = Mutex::new(false);

/// What asks this program to end: Ctrl-C and `kill`. A signal that was ignored when
/// this program was started stays ignored. A shell without job control wants that for
/// commands in the background, and `nohup` for its command.
pub struct Signals {
    interrupt: Option<Signal>,
    terminate: Option<Signal>,
    first: Option<Instant>,
}

impl Signals {
    /// To be called once.
    pub fn new() -> anyhow::Result<Self> {
        const FAILED: &str = "cannot wait for signals";
        let stderr = stderr::get();
        let of = |signal: libc::c_int| {
            if is_ignored(signal) {
                return Ok(None);
            }
            let note = move || {
                let (first, other) = (Ordering::SeqCst, Ordering::SeqCst);
                let _ = RECEIVED.compare_exchange(0, signal, first, other);
                stderr.hurry();
            };
            // SAFETY: a handler may use atomic numbers and `hurry`.
            unsafe { signal_hook_registry::register(signal, note) }.context(FAILED)?;
            let received = tokio::signal::unix::signal(SignalKind::from_raw(signal));
            received.context(FAILED).map(Some)
        };
        Ok(Self {
            interrupt: of(libc::SIGINT)?,
            terminate: of(libc::SIGTERM)?,
            first: None,
        })
    }

    /// Which one has arrived.
    pub async fn next(&mut self) -> libc::c_int {
        async fn receive(signal: &mut Option<Signal>) {
            match signal {
                Some(signal) => drop(signal.recv().await),
                None => std::future::pending().await,
            }
        }
        let signal = loop {
            let signal = tokio::select! {
                _ = receive(&mut self.interrupt) => libc::SIGINT,
                _ = receive(&mut self.terminate) => libc::SIGTERM,
            };
            match self.first {
                Some(first) if first.elapsed() < SAME => {}
                _ => break signal,
            }
        };
        self.first.get_or_insert_with(Instant::now);
        signal
    }
}

pub fn is_ignored(signal: libc::c_int) -> bool {
    // SAFETY: all zeros are a valid value, and without a new action, this only
    // writes the present one to it.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        libc::sigaction(signal, std::ptr::null(), &mut action) == 0
            && action.sa_sigaction == libc::SIG_IGN
    }
}

/// Lets signals end this program again. Handlers stay for good otherwise, so
/// nobody could interrupt a write that blocks.
fn default_actions() {
    let is_ending = lock(&IS_ENDING);
    if *is_ending {
        return;
    }
    let handled = [libc::SIGINT, libc::SIGTERM].into_iter();
    for signal in handled.filter(|&signal| !is_ignored(signal)) {
        // SAFETY: the default action runs no code of this program. Tokio
        // does not need its handler, as nothing waits for signals any more.
        unsafe { libc::signal(signal, libc::SIG_DFL) };
    }
}

/// If a signal has arrived, end this program the way it would have done without a
/// handler. A shell only leaves a loop of commands if it sees that Ctrl-C has ended
/// one of them. To be called when everything is written.
pub fn end_if_interrupted() {
    let signal = RECEIVED.load(Ordering::SeqCst);
    if signal != 0 {
        die_of(signal);
    }
}

fn die_of(signal: libc::c_int) -> ! {
    default_actions();
    // The next one may set handlers of its own, which other threads must not take away.
    *lock(&IS_ENDING) = true;
    netanvil_dashboard::interrupt_others(let_readers_finish);
    // SAFETY: both are always safe to call. An ordinary exit would take apart what
    // other threads are still using.
    unsafe {
        libc::raise(signal);
        // The first process of a container ignores it. This is what a shell makes
        // of the signal.
        libc::_exit(128 + signal)
    }
}

/// Whoever reads the result from a pipe is about to be interrupted as well. Let them finish
/// before that. Some only begin when they know that this is all.
fn let_readers_finish() {
    let stdout = stderr::metadata(&std::io::stdout()).map(|file| file.file_type());
    if !stdout.is_some_and(|kind| kind.is_fifo() || kind.is_socket()) {
        return;
    }
    if let Ok(nowhere) = File::options().write(true).open("/dev/null") {
        // SAFETY: this closes the pipe here, and what is still printed goes nowhere.
        let close = |stream| unsafe { libc::dup2(nowhere.as_raw_fd(), stream) };
        // As with 2>&1.
        if stderr::is_stdout() {
            stderr::get().close_again();
            close(libc::STDERR_FILENO);
        }
        close(libc::STDOUT_FILENO);
    }
    std::thread::sleep(LAST_WORDS);
}

/// How signals end the commands that run one test. The first one stops the load, so
/// that there is a result, and the second one ends the wait for the requests in
/// flight. If there is no end soon after that, or with a third one, the program is
/// left without a result.
///
/// It needs no help from the threads that run the test, which may be busy with
/// loading a plugin.
pub struct Interrupts(Arc<Mutex<Interruptible>>);

/// Ends the load, and the second time the wait as well. Returns whether that cuts
/// something off.
type Stop = Box<dyn Fn(Nth) -> bool + Send>;

#[derive(Clone, Copy, PartialEq)]
pub enum Nth {
    First,
    Second,
}

#[derive(Default)]
struct Interruptible {
    /// Until this is there, nothing was sent, so there is nothing to wait for.
    stop: Option<Stop>,
    /// Only requests in flight are missing.
    is_draining: bool,
    /// A signal has cut something off.
    was_stopped: bool,
    /// The result is known. Nothing else may be written to stdout any more.
    is_over: bool,
    /// The next signal is not the same as the first one.
    is_next_another: bool,
    temporary: Option<PathBuf>,
}

impl Interrupts {
    /// Handle signals from now on. `last_words` are for the case that the test is
    /// left without a result.
    pub fn start(output: OutputFormat, last_words: &'static str) -> anyhow::Result<Self> {
        let shared = Arc::<Mutex<Interruptible>>::default();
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
                    let signal = signals.next().await;
                    if !interrupt(&test, Nth::First, signal) {
                        let error = "the test was stopped by a signal before it started";
                        leave(&test, error, output);
                    }
                    let second = tokio::time::timeout(SAME, signals.next()).await;
                    expect_another(&test);
                    let signal = match second {
                        Ok(signal) => signal,
                        Err(_) => signals.next().await,
                    };
                    interrupt(&test, Nth::Second, signal);
                    let _ = tokio::time::timeout(PATIENCE, signals.next()).await;
                    leave(&test, last_words, output);
                })
            })
            .context("cannot wait for signals")?;
        Ok(Self(shared))
    }

    /// A directory that is removed however this program ends, except by a signal
    /// after [`end`](Self::end).
    pub fn temporary_dir(&self) -> std::io::Result<tempfile::TempDir> {
        // If the program is being left, this waits forever.
        let mut test = lock(&self.0);
        let dir = tempfile::tempdir()?;
        test.temporary = Some(dir.path().into());
        Ok(dir)
    }

    /// The test is about to run.
    pub fn test_starts(&self, stop: impl Fn(Nth) -> bool + Send + 'static) {
        lock(&self.0).stop = Some(Box::new(stop));
    }

    /// To be called when the test sends no more requests.
    pub fn on_drain(&self) -> impl FnOnce() + Send + 'static {
        let test = self.0.clone();
        move || lock(&test).is_draining = true
    }

    /// The test is over. From now on, signals end this program as usual, so that
    /// they can interrupt a write that blocks. Returns whether one has stopped the
    /// test.
    pub fn end(self) -> bool {
        let mut test = lock(&self.0);
        test.is_over = true;
        // Otherwise, the first signal may arrive once more and must not end the
        // program before the result is written.
        if RECEIVED.load(Ordering::SeqCst) == 0 || test.is_next_another {
            default_actions();
        }
        test.was_stopped
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The first signal does not arrive again.
fn expect_another(test: &Mutex<Interruptible>) {
    let mut test = lock(test);
    test.is_next_another = true;
    if test.is_over {
        default_actions();
    }
}

/// Returns `false` if there is no test yet.
fn interrupt(test: &Mutex<Interruptible>, nth: Nth, signal: libc::c_int) -> bool {
    let mut test = lock(test);
    let test = &mut *test;
    let Some(stop) = &test.stop else {
        return false;
    };
    if test.is_over {
        return true;
    }
    if nth == Nth::Second {
        // Said before the others hear of it. What they write then, such as that
        // requests are left unfinished, must not come before the reason.
        tracing::warn!("not waiting for the last requests any longer");
        stop(nth);
        test.was_stopped = true;
    } else {
        let stops = stop(nth) && !test.is_draining;
        test.was_stopped |= stops;
        tracing::warn!(
            "{}",
            match stops {
                true => {
                    "stopping the test, waiting for its last requests; to end that, \
                     interrupt this again"
                }
                false => {
                    "the test is over, waiting for its last requests; to end that, \
                     interrupt this again"
                }
            }
        );
    }
    netanvil_dashboard::received(signal);
    true
}

/// End the program without the threads that run the test.
fn leave(test: &Mutex<Interruptible>, error: &'static str, output: OutputFormat) -> ! {
    // Never released, so that nobody writes a result meanwhile.
    let test = lock(test);
    if !test.is_over {
        // Also what was said while a view was on the terminal.
        netanvil_dashboard::restore(LAST_WORDS);
        stderr::get().uncover(Duration::ZERO);
        if let Some(dir) = &test.temporary {
            // Only temporary files are lost, or left behind.
            let _ = std::fs::remove_dir_all(dir);
        }
        let (done, is_done) = mpsc::channel();
        let words = std::thread::Builder::new().spawn(move || {
            note(format_args!("Error: {error}\n"));
            stderr::get().flush();
            output.failure(error);
            let _ = done.send(());
        });
        if words.is_ok() {
            let _ = is_done.recv_timeout(LAST_WORDS);
        }
    }
    die_of(RECEIVED.load(Ordering::SeqCst))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_second_signal_is_said_before_the_test_hears_of_it() {
        let said = Arc::<Mutex<Vec<u8>>>::default();
        let into = said.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || Said(into.clone()))
            .finish();
        let test = Mutex::<Interruptible>::default();
        // As the workers, who say so when they leave requests unfinished.
        lock(&test).stop = Some(Box::new(|_| {
            tracing::warn!("exiting with unfinished requests");
            true
        }));

        tracing::subscriber::with_default(subscriber, || {
            assert!(interrupt(&test, Nth::Second, libc::SIGINT));
        });

        let said = String::from_utf8(lock(&said).clone()).unwrap();
        let reason = said.find("not waiting for the last requests");
        let effect = said.find("exiting with unfinished requests");
        assert!(reason.is_some() && reason < effect, "{said}");
        assert!(lock(&test).was_stopped);
    }

    struct Said(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Said {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            lock(&self.0).extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
}
