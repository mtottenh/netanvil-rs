//! CPU isolation: migrate system threads off hot-path cores.
//!
//! Walks `/proc/*/task/*/comm` and uses `sched_setaffinity` to move
//! non-essential threads to housekeeping cores, shielding the timer
//! and I/O worker cores from scheduling noise.
//!
//! Similar in spirit to `cset shield` or `tuna --isolate`, but done
//! in-process so no external tooling is required.
//!
//! [`crate::placement`] decides which cores these are.

use std::sync::Mutex;

use netanvil_topology::{affinity, set_affinity, CpuId, CpuSet, Thread, Topology};

/// CPUs this process claimed with [`shield_hot_cores`]. Shielding moves the
/// process's own threads away as well, so their affinity no longer tells that
/// these CPUs are available to the engine.
static SHIELDED: Mutex<CpuSet> = Mutex::new(CpuSet::new());

/// The CPUs the engine may use: those of the calling thread, plus CPUs claimed
/// by [`shield_hot_cores`].
pub fn allowed_cpus() -> CpuSet {
    // Without affinity on this system, any CPU can be used.
    let own = affinity(Thread::Current).unwrap_or_else(|_| Topology::detect().cpus().clone());
    &own | &SHIELDED.lock().unwrap()
}

/// Whether [`shield_hot_cores`] has moved this process away from its CPUs.
pub(crate) fn is_shielded() -> bool {
    !SHIELDED.lock().unwrap().is_empty()
}

/// How many CPUs this process may use at the same time because of a control
/// group, rounded down. `None` if that is not fewer than the calling thread's
/// affinity allows.
pub(crate) fn cpu_quota() -> Option<usize> {
    let usable = std::thread::available_parallelism().ok()?.get();
    (usable < affinity(Thread::Current).ok()?.len()).then_some(usable)
}

/// Restores the calling thread's CPU affinity when dropped.
///
/// The engine runs its coordinator on the thread that called it, which must
/// not stay confined to one CPU afterwards.
pub struct AffinityGuard {
    /// `None` if the system does not tell. Then it cannot be changed either.
    original: Option<CpuSet>,
    /// Affinity belongs to a thread, so the guard must stay on it.
    _not_send: std::marker::PhantomData<*const ()>,
}

impl AffinityGuard {
    pub fn save() -> Self {
        Self {
            original: affinity(Thread::Current).ok(),
            _not_send: std::marker::PhantomData,
        }
    }
}

impl Drop for AffinityGuard {
    fn drop(&mut self) {
        if let Some(original) = &self.original {
            if let Err(e) = set_affinity(Thread::Current, original) {
                tracing::warn!("could not restore the CPU affinity of the calling thread: {e}");
            }
        }
    }
}

/// Attempt to migrate all system threads off `hot_cores` onto `housekeeping_core`.
///
/// Iterates every thread on the system (via `/proc/*/task/`), reads its
/// name from `comm`, and calls `sched_setaffinity` to confine it to the
/// housekeeping core — unless the thread is a per-CPU kernel thread that
/// must not be moved (softirq handlers, migration threads, etc.).
///
/// Best-effort: permission errors and races (threads exiting mid-scan)
/// are silently skipped. Returns `(migrated, skipped, failed)` counts.
///
/// # When to call
///
/// Call **before** spawning hot-path threads. The caller's own thread
/// should already be pinned to `housekeeping_core` so that any children
/// it spawns afterwards inherit the restricted affinity.
#[cfg(target_os = "linux")]
pub fn shield_hot_cores(hot_cores: &CpuSet, housekeeping_core: CpuId) -> ShieldResult {
    use std::fs;

    *SHIELDED.lock().unwrap() = hot_cores.clone();

    // Build the target CPU set (just the housekeeping core).
    let housekeeping = CpuSet::from_iter([housekeeping_core]);

    let mut result = ShieldResult::default();

    let proc_dir = match fs::read_dir("/proc") {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!("cannot read /proc: {e}");
            return result;
        }
    };

    for entry in proc_dir.flatten() {
        let name = entry.file_name();
        let pid_str = name.to_string_lossy();

        // Only numeric directories (PIDs).
        let pid: u32 = match pid_str.parse() {
            Ok(p) => p,
            Err(_) => continue,
        };

        let task_dir = format!("/proc/{pid}/task");
        let tasks = match fs::read_dir(&task_dir) {
            Ok(d) => d,
            Err(_) => continue, // process may have exited
        };

        for task_entry in tasks.flatten() {
            let tid: i32 = match task_entry.file_name().to_string_lossy().parse() {
                Ok(t) => t,
                Err(_) => continue,
            };

            // Read thread name.
            let comm_path = format!("/proc/{pid}/task/{tid}/comm");
            let comm = match fs::read_to_string(&comm_path) {
                Ok(c) => c.trim().to_string(),
                Err(_) => continue,
            };

            // Skip per-CPU kernel threads that must stay pinned.
            if should_skip(&comm) {
                result.skipped += 1;
                continue;
            }

            // Read current affinity — skip if it doesn't overlap hot cores.
            let Ok(current) = affinity(Thread::Id(tid)) else {
                continue; // EPERM or thread exited
            };
            if (&current & hot_cores).is_empty() {
                continue; // already off hot cores
            }

            // Migrate to housekeeping core.
            if set_affinity(Thread::Id(tid), &housekeeping).is_ok() {
                result.migrated += 1;
                tracing::trace!(pid, tid, comm, "migrated to housekeeping core");
            } else {
                result.failed += 1;
                tracing::trace!(pid, tid, comm, "failed to migrate");
            }
        }
    }

    result
}

#[cfg(not(target_os = "linux"))]
pub fn shield_hot_cores(_hot_cores: &CpuSet, _housekeeping_core: CpuId) -> ShieldResult {
    ShieldResult::default()
}

/// Make all online CPUs available again if an earlier [`shield_hot_cores`] run
/// has confined this process.
///
/// Such a run may have migrated PID 1 (systemd) to a single housekeeping core.
/// Processes started by it inherit that mask, and would see only one CPU on a
/// multi-core machine. Any other restriction, such as `taskset`, was chosen for
/// this process and is kept.
///
/// Call this **before** asking for the available CPUs.
#[cfg(target_os = "linux")]
pub fn undo_inherited_shield() {
    let cpus = |thread| affinity(thread).unwrap_or_default();
    // PID 1 itself (in a container) has not inherited anything.
    if std::process::id() != 1 && is_inherited_shield(&cpus(Thread::Current), &cpus(Thread::Id(1)))
    {
        reset_affinity();
    }
}

#[cfg(not(target_os = "linux"))]
pub fn undo_inherited_shield() {}

#[cfg(any(target_os = "linux", test))]
fn is_inherited_shield(own_cpus: &CpuSet, init_cpus: &CpuSet) -> bool {
    own_cpus.len() == 1 && own_cpus == init_cpus
}

/// Reset the calling thread's CPU affinity to all online CPUs.
#[cfg(target_os = "linux")]
fn reset_affinity() {
    let topology = Topology::detect();
    let online = topology.cpus();
    match set_affinity(Thread::Current, online) {
        Ok(()) => tracing::info!(
            online_cpus = online.len(),
            "reset process CPU affinity to all online CPUs"
        ),
        Err(e) => tracing::warn!("sched_setaffinity reset failed: {e}"),
    }
}

/// Counts from a [`shield_hot_cores`] sweep.
#[derive(Debug, Default)]
pub struct ShieldResult {
    /// Threads successfully migrated to the housekeeping core.
    pub migrated: usize,
    /// Threads intentionally skipped (per-CPU kernel threads).
    pub skipped: usize,
    /// Threads where `sched_setaffinity` failed (EPERM, etc.).
    pub failed: usize,
}

// ---------------------------------------------------------------------------
// Per-CPU kernel thread detection
// ---------------------------------------------------------------------------

/// Kernel thread comm prefixes that must NOT be migrated.
/// These are per-CPU bound and handle hardware/software interrupts.
const SKIP_COMM_PREFIXES: &[&str] = &[
    "ksoftirqd/",   // per-CPU software interrupt handler
    "migration/",   // per-CPU thread migration
    "watchdog/",    // per-CPU NMI watchdog
    "cpuhp/",       // CPU hotplug callback
    "idle_inject/", // per-CPU power management
    "rcuc/",        // per-CPU RCU callback
];

/// Returns `true` if the thread name indicates a per-CPU kernel thread
/// that should not be migrated off its assigned core.
fn should_skip(comm: &str) -> bool {
    // Explicit per-CPU prefixes.
    if SKIP_COMM_PREFIXES
        .iter()
        .any(|prefix| comm.starts_with(prefix))
    {
        return true;
    }

    // kworker/N:M is per-CPU bound; kworker/uN:M is unbound (can move).
    if let Some(rest) = comm.strip_prefix("kworker/") {
        return !rest.starts_with('u');
    }

    false
}

#[cfg(test)]
mod tests {
    use netanvil_topology::pin_current_thread;
    use netanvil_topology::testing::cpus;

    use super::*;

    #[test]
    fn only_a_mask_shared_with_init_is_an_inherited_shield() {
        let inherited = |own, init| is_inherited_shield(&cpus(own), &cpus(init));
        assert!(inherited("3", "3"));
        // Chosen for this process alone.
        assert!(!inherited("3", "0-3"));
        assert!(!inherited("0-1", "3"));
        // Restricted, but not by a shield, which leaves a single CPU.
        assert!(!inherited("0-1", "0-1"));
        assert!(!inherited("", ""));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn undoing_an_inherited_shield_keeps_other_restrictions() {
        // Affinity is per thread; do not disturb the test runner's.
        std::thread::spawn(|| {
            let init = affinity(Thread::Id(1)).unwrap();
            let cpu = allowed_cpus().iter().next().unwrap();
            let one = CpuSet::from_iter([cpu]);
            if init == one {
                return; // a machine that really is confined
            }
            pin_current_thread(cpu).unwrap();
            undo_inherited_shield();
            assert_eq!(allowed_cpus(), one);
        })
        .join()
        .unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn affinity_guard_restores_the_mask() {
        // Affinity is per thread; do not disturb the test runner's.
        std::thread::spawn(|| {
            let before = allowed_cpus();
            {
                let _guard = AffinityGuard::save();
                pin_current_thread(before.iter().next().unwrap()).unwrap();
                assert_eq!(allowed_cpus().len(), 1);
            }
            assert_eq!(allowed_cpus(), before);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn skip_softirqd() {
        assert!(should_skip("ksoftirqd/0"));
        assert!(should_skip("ksoftirqd/3"));
    }

    #[test]
    fn skip_percpu_kworker() {
        assert!(should_skip("kworker/2:0"));
        assert!(should_skip("kworker/0:1H"));
    }

    #[test]
    fn allow_unbound_kworker() {
        assert!(!should_skip("kworker/u8:2"));
        assert!(!should_skip("kworker/u16:0"));
    }

    #[test]
    fn skip_migration_and_watchdog() {
        assert!(should_skip("migration/1"));
        assert!(should_skip("watchdog/0"));
    }

    #[test]
    fn allow_regular_threads() {
        assert!(!should_skip("sshd"));
        assert!(!should_skip("nginx"));
        assert!(!should_skip("netanvil-io-0"));
        assert!(!should_skip("systemd-journal"));
    }
}
