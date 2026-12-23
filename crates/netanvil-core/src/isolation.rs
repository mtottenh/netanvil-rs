//! CPU isolation: migrate system threads off hot-path cores.
//!
//! Walks `/proc/*/task/*/comm` and uses `sched_setaffinity` to move
//! non-essential threads to housekeeping cores, shielding the timer
//! and I/O worker cores from scheduling noise.
//!
//! Similar in spirit to `cset shield` or `tuna --isolate`, but done
//! in-process so no external tooling is required.
//!
//! Also decides which CPU each engine thread runs on, see [`CoreLayout`].

use std::sync::Mutex;

/// CPUs this process claimed with [`shield_hot_cores`]. Shielding moves the
/// process's own threads away as well, so their affinity no longer tells that
/// these CPUs are available to the engine.
static SHIELDED: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// The CPUs the engine may use, in ascending order: the affinity mask of the
/// calling thread (which reflects `taskset` and container cpusets), plus CPUs
/// claimed by [`shield_hot_cores`].
pub fn allowed_cpus() -> Vec<usize> {
    let mut cpus = Affinity::current().map_or_else(
        || {
            let n = std::thread::available_parallelism().map_or(1, |n| n.get());
            (0..n).collect()
        },
        |affinity| affinity.cpus(),
    );
    cpus.extend(SHIELDED.lock().unwrap().iter());
    cpus.sort_unstable();
    cpus.dedup();
    cpus
}

/// CPUs of all tests that are running in this process.
static CLAIMED: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// The CPUs of one test. No other test of this process gets them until this is
/// dropped: two timer threads on the same CPU would starve each other.
pub struct CpuClaim {
    layout: CoreLayout,
    claimed: &'static Mutex<Vec<usize>>,
}

impl CpuClaim {
    /// Claim CPUs that the calling thread may use for a test with this many
    /// workers. Threads for which none are left are not pinned.
    pub fn new(num_workers: usize) -> Self {
        Self::among(&allowed_cpus(), num_workers, &CLAIMED)
    }

    fn among(allowed: &[usize], num_workers: usize, claimed: &'static Mutex<Vec<usize>>) -> Self {
        let mut taken = claimed.lock().unwrap();
        let mut free = allowed.to_vec();
        free.retain(|cpu| !taken.contains(cpu));
        let layout = CoreLayout::new(&free, num_workers);
        taken.extend(layout.cpus());
        Self { layout, claimed }
    }

    pub fn layout(&self) -> &CoreLayout {
        &self.layout
    }
}

impl Drop for CpuClaim {
    fn drop(&mut self) {
        let mut claimed = self.claimed.lock().unwrap();
        claimed.retain(|&cpu| !self.layout.cpus().any(|own| own == cpu));
    }
}

/// How many I/O workers a test with `num_cores` in its configuration runs.
pub fn worker_count(num_cores: usize) -> usize {
    match num_cores {
        0 => default_worker_count(),
        n => n,
    }
}

/// How many I/O workers to run by default: one per available CPU, minus one
/// each for the timer thread and the coordinator.
pub fn default_worker_count() -> usize {
    let shielded = !SHIELDED.lock().unwrap().is_empty();
    let mut cpus = allowed_cpus().len();
    if !shielded {
        // Also honours cgroup CPU quotas, but only sees the caller's affinity.
        cpus = cpus.min(std::thread::available_parallelism().map_or(1, |n| n.get()));
    }
    cpus.saturating_sub(2).max(1)
}

/// How many CPUs this process may use at the same time because of a control
/// group, rounded down. `None` if that is not fewer than the calling thread's
/// affinity allows.
pub fn cpu_quota() -> Option<usize> {
    let usable = std::thread::available_parallelism().ok()?.get();
    (usable < Affinity::current()?.cpus().len()).then_some(usable)
}

/// Assignment of engine threads to CPUs. `None` leaves a thread unpinned,
/// because there are not enough CPUs for it to have its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreLayout {
    pub timer: Option<usize>,
    pub workers: Vec<Option<usize>>,
    /// Coordinator, control API and other housekeeping.
    pub coordinator: Option<usize>,
}

impl CoreLayout {
    /// Hand out `cpus` in order: timer, then workers, then coordinator.
    pub fn new(cpus: &[usize], num_workers: usize) -> Self {
        let mut cpus = cpus.iter().copied();
        Self {
            timer: cpus.next(),
            workers: (0..num_workers).map(|_| cpus.next()).collect(),
            coordinator: cpus.next(),
        }
    }

    fn cpus(&self) -> impl Iterator<Item = usize> + '_ {
        let workers = self.workers.iter().copied();
        [self.timer, self.coordinator]
            .into_iter()
            .chain(workers)
            .flatten()
    }

    /// CPUs of the threads that must not be disturbed.
    pub fn hot_cpus(&self) -> Vec<usize> {
        self.timer
            .into_iter()
            .chain(self.workers.iter().copied().flatten())
            .collect()
    }
}

/// A thread's CPU affinity mask.
#[derive(Clone)]
struct Affinity {
    #[cfg(target_os = "linux")]
    set: libc::cpu_set_t,
}

#[cfg(target_os = "linux")]
impl Affinity {
    /// Affinity of the calling thread.
    fn current() -> Option<Self> {
        Self::of(0)
    }

    fn of(pid: libc::pid_t) -> Option<Self> {
        let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::sched_getaffinity(pid, std::mem::size_of_val(&set), &mut set) };
        (rc == 0).then_some(Self { set })
    }

    fn single(cpu: usize) -> Option<Self> {
        if cpu >= libc::CPU_SETSIZE as usize {
            return None;
        }
        let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        unsafe { libc::CPU_SET(cpu, &mut set) };
        Some(Self { set })
    }

    fn cpus(&self) -> Vec<usize> {
        (0..libc::CPU_SETSIZE as usize)
            .filter(|&cpu| unsafe { libc::CPU_ISSET(cpu, &self.set) })
            .collect()
    }

    /// Apply to the calling thread.
    fn apply(&self) -> bool {
        unsafe { libc::sched_setaffinity(0, std::mem::size_of_val(&self.set), &self.set) == 0 }
    }
}

#[cfg(not(target_os = "linux"))]
impl Affinity {
    fn current() -> Option<Self> {
        None
    }

    fn cpus(&self) -> Vec<usize> {
        Vec::new()
    }

    fn apply(&self) -> bool {
        false
    }
}

/// Pin the calling thread to one CPU. Returns whether that worked.
pub fn pin_current_thread(cpu: usize) -> bool {
    #[cfg(target_os = "linux")]
    return Affinity::single(cpu).is_some_and(|affinity| affinity.apply());
    #[cfg(not(target_os = "linux"))]
    core_affinity::set_for_current(core_affinity::CoreId { id: cpu })
}

/// Restores the calling thread's CPU affinity when dropped.
///
/// The engine runs its coordinator on the thread that called it, which must
/// not stay confined to one CPU afterwards.
pub struct AffinityGuard {
    original: Option<Affinity>,
    /// Affinity belongs to a thread, so the guard must stay on it.
    _not_send: std::marker::PhantomData<*const ()>,
}

impl AffinityGuard {
    pub fn save() -> Self {
        Self {
            original: Affinity::current(),
            _not_send: std::marker::PhantomData,
        }
    }
}

impl Drop for AffinityGuard {
    fn drop(&mut self) {
        if let Some(original) = &self.original {
            if !original.apply() {
                tracing::warn!("could not restore the CPU affinity of the calling thread");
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
pub fn shield_hot_cores(hot_cores: &[usize], housekeeping_core: usize) -> ShieldResult {
    use std::collections::HashSet;
    use std::fs;

    let hot_set: HashSet<usize> = hot_cores.iter().copied().collect();
    *SHIELDED.lock().unwrap() = hot_cores.to_vec();

    // Build the target CPU set (just the housekeeping core).
    let mut housekeeping_cpuset: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    unsafe {
        libc::CPU_ZERO(&mut housekeeping_cpuset);
        libc::CPU_SET(housekeeping_core, &mut housekeeping_cpuset);
    }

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
            let tid: libc::pid_t = match task_entry.file_name().to_string_lossy().parse() {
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
            let mut current: libc::cpu_set_t = unsafe { std::mem::zeroed() };
            let ret = unsafe {
                libc::sched_getaffinity(tid, std::mem::size_of::<libc::cpu_set_t>(), &mut current)
            };
            if ret != 0 {
                continue; // EPERM or thread exited
            }

            let on_hot = hot_set
                .iter()
                .any(|&core| unsafe { libc::CPU_ISSET(core, &current) });
            if !on_hot {
                continue; // already off hot cores
            }

            // Migrate to housekeeping core.
            let ret = unsafe {
                libc::sched_setaffinity(
                    tid,
                    std::mem::size_of::<libc::cpu_set_t>(),
                    &housekeeping_cpuset,
                )
            };
            if ret == 0 {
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
pub fn shield_hot_cores(_hot_cores: &[usize], _housekeeping_core: usize) -> ShieldResult {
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
    let cpus = |pid| Affinity::of(pid).map_or(Vec::new(), |affinity| affinity.cpus());
    // PID 1 itself (in a container) has not inherited anything.
    if std::process::id() != 1 && is_inherited_shield(&cpus(0), &cpus(1)) {
        reset_affinity();
    }
}

#[cfg(not(target_os = "linux"))]
pub fn undo_inherited_shield() {}

#[cfg(any(target_os = "linux", test))]
fn is_inherited_shield(own_cpus: &[usize], init_cpus: &[usize]) -> bool {
    own_cpus.len() == 1 && own_cpus == init_cpus
}

/// Reset the calling thread's CPU affinity to all online CPUs. Returns the
/// number of online CPUs, or 0 on failure.
#[cfg(target_os = "linux")]
fn reset_affinity() -> usize {
    use std::fs;

    // Read the set of online CPUs from sysfs (e.g. "0-3" or "0-3,5,7-9").
    let online = match fs::read_to_string("/sys/devices/system/cpu/online") {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("cannot read /sys/devices/system/cpu/online: {e}");
            return 0;
        }
    };

    let mut cpuset: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    unsafe { libc::CPU_ZERO(&mut cpuset) };
    let mut count = 0usize;

    for part in online.trim().split(',') {
        if let Some((lo, hi)) = part.split_once('-') {
            let lo: usize = lo.parse().unwrap_or(0);
            let hi: usize = hi.parse().unwrap_or(0);
            for cpu in lo..=hi {
                unsafe { libc::CPU_SET(cpu, &mut cpuset) };
                count += 1;
            }
        } else if let Ok(cpu) = part.parse::<usize>() {
            unsafe { libc::CPU_SET(cpu, &mut cpuset) };
            count += 1;
        }
    }

    if count == 0 {
        return 0;
    }

    let ret =
        unsafe { libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &cpuset) };
    if ret != 0 {
        tracing::warn!(
            "sched_setaffinity reset failed: {}",
            std::io::Error::last_os_error()
        );
        return 0;
    }

    tracing::info!(
        online_cpus = count,
        "reset process CPU affinity to all online CPUs"
    );
    count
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
    use super::*;

    #[test]
    fn layout_uses_only_allowed_cpus_in_order() {
        let layout = CoreLayout::new(&[2, 3, 6, 7], 2);
        assert_eq!(layout.timer, Some(2));
        assert_eq!(layout.workers, [Some(3), Some(6)]);
        assert_eq!(layout.coordinator, Some(7));
        assert_eq!(layout.hot_cpus(), [2, 3, 6]);
    }

    #[test]
    fn layout_leaves_threads_unpinned_when_cpus_run_out() {
        let layout = CoreLayout::new(&[4, 5], 3);
        assert_eq!(layout.timer, Some(4));
        assert_eq!(layout.workers, [Some(5), None, None]);
        assert_eq!(layout.coordinator, None);
    }

    #[test]
    fn only_a_mask_shared_with_init_is_an_inherited_shield() {
        assert!(is_inherited_shield(&[3], &[3]));
        // Chosen for this process alone.
        assert!(!is_inherited_shield(&[3], &[0, 1, 2, 3]));
        assert!(!is_inherited_shield(&[0, 1], &[3]));
        // Restricted, but not by a shield, which leaves a single CPU.
        assert!(!is_inherited_shield(&[0, 1], &[0, 1]));
        assert!(!is_inherited_shield(&[], &[]));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn undoing_an_inherited_shield_keeps_other_restrictions() {
        // Affinity is per thread; do not disturb the test runner's.
        std::thread::spawn(|| {
            let init = Affinity::of(1).unwrap().cpus();
            let cpu = allowed_cpus()[0];
            if init == [cpu] {
                return; // a machine that really is confined
            }
            assert!(pin_current_thread(cpu));
            undo_inherited_shield();
            assert_eq!(allowed_cpus(), [cpu]);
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
                assert!(pin_current_thread(before[0]));
                assert_eq!(allowed_cpus(), [before[0]]);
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
    fn tests_that_run_at_the_same_time_do_not_share_cpus() {
        static CLAIMED: Mutex<Vec<usize>> = Mutex::new(Vec::new());
        let claim = |workers| CpuClaim::among(&[0, 1, 2, 3, 4], workers, &CLAIMED);
        let first = claim(1);
        assert_eq!(first.layout(), &CoreLayout::new(&[0, 1, 2], 1));
        let second = claim(2);
        assert_eq!(second.layout(), &CoreLayout::new(&[3, 4], 2));
        let third = claim(1);
        assert_eq!(third.layout(), &CoreLayout::new(&[], 1));
        drop(third);
        drop(first);
        assert_eq!(claim(1).layout(), &CoreLayout::new(&[0, 1, 2], 1));
        drop(second);
        assert!(CLAIMED.lock().unwrap().is_empty());
    }

    #[test]
    fn allow_regular_threads() {
        assert!(!should_skip("sshd"));
        assert!(!should_skip("nginx"));
        assert!(!should_skip("netanvil-io-0"));
        assert!(!should_skip("systemd-journal"));
    }
}
