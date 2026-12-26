//! Threads of earlier tests that did not end.
//!
//! A thread cannot be killed, so one that is stuck in foreign code, such as a
//! plugin, is left behind. It keeps using its core and memory, which whoever
//! runs several tests in one process has to know.

#![allow(
    clippy::disallowed_methods,
    reason = "about the threads of the whole process, whatever clock the thread that asks is on"
)]

use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long the threads of a test that has ended may still take before they count
/// as stuck. Whatever has to wait for them waits that long. They notice the end
/// within milliseconds, except while they are being set up, for example with a
/// plugin.
pub const THREAD_EXIT_TIMEOUT: Duration = Duration::from_secs(5);

static LEFTOVER: Mutex<Vec<(Instant, JoinHandle<()>)>> = Mutex::new(Vec::new());

/// Remember a thread that nobody waits for any more.
pub(crate) fn leave_behind(thread: JoinHandle<()>) {
    if !thread.is_finished() {
        LEFTOVER.lock().unwrap().push((Instant::now(), thread));
    }
}

/// How many threads of earlier tests in this process are still running, at
/// least this long after they were given up. When there are none, their CPUs are
/// free as well.
pub fn leftover_threads(since: Duration) -> usize {
    let mut threads = LEFTOVER.lock().unwrap();
    threads.retain(|(_, thread)| !thread.is_finished());
    let old = |(left, _): &&(Instant, JoinHandle<()>)| left.elapsed() >= since;
    threads.iter().filter(old).count()
}
