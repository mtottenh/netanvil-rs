//! Threads of earlier tests that did not end.
//!
//! A thread cannot be killed, so one that is stuck in foreign code, such as a
//! plugin, is left behind. It keeps using its core and memory, which whoever
//! runs several tests in one process has to know.

use std::sync::Mutex;
use std::thread::JoinHandle;

static LEFTOVER: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

/// Remember a thread that nobody waits for any more.
pub(crate) fn leave_behind(thread: JoinHandle<()>) {
    if !thread.is_finished() {
        LEFTOVER.lock().unwrap().push(thread);
    }
}

/// How many threads of earlier tests in this process are still running.
pub fn leftover_threads() -> usize {
    let mut threads = LEFTOVER.lock().unwrap();
    threads.retain(|thread| !thread.is_finished());
    threads.len()
}
