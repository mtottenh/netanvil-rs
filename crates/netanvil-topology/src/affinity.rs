//! On which CPUs a thread may run.

use std::io;

use crate::{CpuId, CpuSet};

/// A thread of this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Thread {
    Current,
    /// By the ID of the kernel. That of a process is its main thread.
    Id(i32),
}

#[cfg(target_os = "linux")]
impl Thread {
    fn raw(self) -> libc::pid_t {
        match self {
            Self::Current => 0,
            Self::Id(id) => id,
        }
    }
}

/// The CPUs that the current thread may use: its affinity mask, which reflects
/// `taskset` and the CPU sets of containers.
///
/// **For a pinned thread, that is the one CPU it is pinned to**, and new threads
/// inherit it. To find out what the process may use, ask before pinning.
///
/// A CPU quota is something else and does not show here. If the system does not
/// tell, the result is as many CPUs as the standard library counts.
pub fn usable_cpus() -> CpuSet {
    affinity(Thread::Current).unwrap_or_else(|_| {
        let n = std::thread::available_parallelism().map_or(1, |n| n.get());
        (0..n).map(CpuId).collect()
    })
}

/// The affinity mask of a thread. Only on Linux.
pub fn affinity(thread: Thread) -> io::Result<CpuSet> {
    #[cfg(target_os = "linux")]
    return CpuSet::read_words(|words| {
        // SAFETY: the pointer is valid for writing as many bytes. The type is
        // only a name for a bit mask whose size is the second argument.
        let rc = unsafe {
            libc::sched_getaffinity(
                thread.raw(),
                std::mem::size_of_val(words),
                words.as_mut_ptr().cast::<libc::cpu_set_t>(),
            )
        };
        check(rc)
    });
    #[cfg(not(target_os = "linux"))]
    {
        let _ = thread;
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// Let a thread run on these CPUs only. Only on Linux.
pub fn set_affinity(thread: Thread, cpus: &CpuSet) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let words = cpus.words();
        // SAFETY: as above, for reading.
        check(unsafe {
            libc::sched_setaffinity(
                thread.raw(),
                std::mem::size_of_val(words),
                words.as_ptr().cast::<libc::cpu_set_t>(),
            )
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (thread, cpus);
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// Let the current thread run on this CPU only. Only on Linux.
pub fn pin_current_thread(cpu: CpuId) -> io::Result<()> {
    set_affinity(Thread::Current, &CpuSet::from_iter([cpu]))
}

/// The CPU on which the current thread is at this moment.
#[inline]
pub fn current_cpu() -> Option<CpuId> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: the call takes no arguments and touches no memory of ours.
        let cpu = unsafe { libc::sched_getcpu() };
        usize::try_from(cpu).ok().map(CpuId)
    }
    #[cfg(not(target_os = "linux"))]
    None
}

#[cfg(target_os = "linux")]
fn check(rc: libc::c_int) -> io::Result<()> {
    match rc {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn a_pinned_thread_stays_on_its_cpu() {
        // Affinity is per thread; do not disturb the test runner's.
        std::thread::spawn(|| {
            let before = usable_cpus();
            let cpu = before.iter().last().unwrap();
            pin_current_thread(cpu).unwrap();
            assert_eq!(current_cpu(), Some(cpu));
            assert_eq!(usable_cpus(), CpuSet::from_iter([cpu]));

            // Another thread can undo it, by the ID of this one.
            // SAFETY: the call takes no arguments.
            let id = Thread::Id(unsafe { libc::gettid() });
            let all = before.clone();
            std::thread::spawn(move || set_affinity(id, &all))
                .join()
                .unwrap()
                .unwrap();
            assert_eq!(affinity(id).unwrap(), before);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn impossible_requests_fail() {
        std::thread::spawn(|| {
            assert!(set_affinity(Thread::Current, &CpuSet::default()).is_err());
            assert!(pin_current_thread(CpuId(500_000)).is_err());
            assert!(affinity(Thread::Id(i32::MAX)).is_err());
        })
        .join()
        .unwrap();
    }
}
