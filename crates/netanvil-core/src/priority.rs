//! How the threads of this process share the CPUs with each other and with other
//! programs, by their nice values.
//!
//! On a machine with too much to do, a busy worker leaves a thread of ordinary
//! priority a tenth of a CPU, and a program that was started with a high nice value
//! nearly nothing. The threads that control a test need little time, but have to
//! get it at once: what they do late is a rate change, a stop, or an answer to a
//! leader that takes this machine for lost.
//!
//! Negative values need `CAP_SYS_NICE` or a limit that allows them (`ulimit -e`).
//! Without, all threads keep the priority that the process was started with.

use std::marker::PhantomData;
use std::sync::OnceLock;

/// Of the timer thread, if it cannot have real-time priority.
pub(crate) const TIMER: i32 = -20;
/// Of the threads that control tests: more than the workers, which can be busy all
/// the time, but less than the timer thread.
/// The limit may not allow this, but still more than the workers have.
const CONTROL: std::ops::Range<i32> = -15..WORKER;
pub(crate) const WORKER: i32 = -10;

/// The nice value of the process, before any thread got another one.
static ORDINARY: OnceLock<i32> = OnceLock::new();

/// While this exists, the thread that created it has more priority than workers.
///
/// Threads that are started meanwhile inherit that. Those that do more than answer
/// and wait should call [`be_ordinary`].
#[must_use]
pub struct Responsive {
    previous: Option<i32>,
    /// Belongs to the thread.
    _not_send: PhantomData<*const ()>,
}

/// Give the current thread the priority of threads that control tests, if this
/// process may do that. It keeps one that is higher.
pub fn stay_responsive() -> Responsive {
    let previous = nice().filter(|&nice| {
        ORDINARY.get_or_init(|| nice);
        raise_from(nice, set_nice)
    });
    if previous.is_none() {
        tracing::debug!("the priority of this control thread stays as it is");
    }
    Responsive {
        previous,
        _not_send: PhantomData,
    }
}

/// To the highest priority of [`CONTROL`] that `set` allows.
fn raise_from(nice: i32, set: impl FnMut(i32) -> bool) -> bool {
    CONTROL.take_while(|&control| control < nice).any(set)
}

impl Drop for Responsive {
    fn drop(&mut self) {
        if let Some(previous) = self.previous {
            // Needs no right, as it is a lower priority.
            set_nice(previous);
        }
    }
}

/// Give up a priority that this thread has inherited from a [`Responsive`] one.
pub fn be_ordinary() {
    if let (Some(&ordinary), Some(_)) = (ORDINARY.get(), nice().filter(|n| CONTROL.contains(n))) {
        set_nice(ordinary);
    }
}

/// Set the nice value of the current thread. Returns whether that was allowed.
#[cfg(target_os = "linux")]
pub(crate) fn set_nice(nice: i32) -> bool {
    // SAFETY: only affects this thread, as on Linux 0 is not the whole process.
    unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, nice) == 0 }
}

/// The nice value of the current thread.
#[cfg(target_os = "linux")]
fn nice() -> Option<i32> {
    // SAFETY: `errno` belongs to this thread. It tells -1 from a failure.
    unsafe {
        *libc::__errno_location() = 0;
        let nice = libc::getpriority(libc::PRIO_PROCESS, 0);
        (nice != -1 || *libc::__errno_location() == 0).then_some(nice)
    }
}

/// Elsewhere, it would be that of the whole process.
#[cfg(not(target_os = "linux"))]
pub(crate) fn set_nice(_: i32) -> bool {
    false
}

#[cfg(not(target_os = "linux"))]
fn nice() -> Option<i32> {
    None
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// On a thread of its own, as this changes its priority.
    fn on_a_thread<T: Send + 'static>(run: impl FnOnce() -> T + Send + 'static) -> T {
        std::thread::spawn(run).join().unwrap()
    }

    #[test]
    fn a_control_thread_gets_its_priority_back() {
        on_a_thread(|| {
            let before = nice().unwrap();
            let guard = stay_responsive();
            let raised = nice().unwrap();
            if raised == before {
                eprintln!("no right to raise the priority, the rest is not tested");
                return;
            }
            assert!(raised < WORKER && raised > TIMER);
            let nested = stay_responsive();
            drop(nested);
            assert_eq!(nice(), Some(raised));

            // A thread that it starts can go back to what is ordinary.
            let inherited = on_a_thread(|| {
                let inherited = nice();
                be_ordinary();
                (inherited, nice())
            });
            assert_eq!(inherited, (Some(raised), ORDINARY.get().copied()));

            drop(guard);
            assert_eq!(nice(), Some(before));
        });
    }

    /// `ulimit -e` can allow workers their priority, but not the first choice here.
    #[test]
    fn a_control_thread_takes_what_the_limit_allows() {
        let raised = |nice, limit| {
            let mut now = nice;
            let was_raised = raise_from(nice, |wanted| {
                let allowed = wanted >= limit;
                if allowed {
                    now = wanted;
                }
                allowed
            });
            assert_eq!(was_raised, now != nice);
            now
        };
        assert_eq!(raised(0, -20), -15);
        assert_eq!(raised(0, -12), -12);
        // Never as much as the workers only, which would be of no use.
        assert_eq!(raised(0, -10), 0);
        assert_eq!(raised(-13, -20), -15);
        assert_eq!(raised(-13, -13), -13);
        assert_eq!(raised(-20, -20), -20);
    }

    #[test]
    fn other_priorities_stay_as_they_are() {
        on_a_thread(|| {
            drop(stay_responsive());
            for other in [TIMER, WORKER, 19] {
                if !set_nice(other) {
                    continue;
                }
                be_ordinary();
                assert_eq!(nice(), Some(other));
            }
            // A higher one than that of control threads.
            if set_nice(TIMER) {
                let _guard = stay_responsive();
                assert_eq!(nice(), Some(TIMER));
            }
        });
    }
}
