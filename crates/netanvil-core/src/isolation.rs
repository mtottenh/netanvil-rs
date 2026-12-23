//! CPU isolation: migrate system threads off hot-path cores.
//!
//! Walks `/proc/*/task/*/comm` and uses `sched_setaffinity` to move
//! non-essential threads to housekeeping cores, shielding the timer
//! and I/O worker cores from scheduling noise.
//!
//! Similar in spirit to `cset shield` or `tuna --isolate`, but done
//! in-process so no external tooling is required.
//!
//! Also decides which CPU each engine thread runs on, see [`CpuClaim`].

use std::fmt::Write;
use std::sync::Mutex;

use netanvil_types::{NetAnvilError, Result};

use crate::topology::{format_cpu_list, parse_cpu_list, Topology};

/// CPUs this process claimed with [`shield_hot_cores`]. Shielding moves the
/// process's own threads away as well, so their affinity no longer tells that
/// these CPUs are available to the engine.
static SHIELDED: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// The CPUs the engine may use, in ascending order: the affinity mask of the
/// calling thread (which reflects `taskset` and container cpusets), plus CPUs
/// claimed by [`shield_hot_cores`].
pub fn allowed_cpus() -> Vec<usize> {
    #[cfg(target_os = "linux")]
    let own = Affinity::current().map(|affinity| affinity.0.cpus());
    #[cfg(not(target_os = "linux"))]
    let own = None;
    let mut cpus: Vec<usize> = own.unwrap_or_else(|| {
        let n = std::thread::available_parallelism().map_or(1, |n| n.get());
        (0..n).collect()
    });
    cpus.extend(SHIELDED.lock().unwrap().iter());
    cpus.sort_unstable();
    cpus.dedup();
    cpus
}

/// The layout for all tests of this process, if the user chose one.
static CHOSEN: Mutex<Option<CoreLayout>> = Mutex::new(None);

/// Use this layout for the tests of this process instead of one that follows
/// from the topology. A test with fewer workers uses the first of its CPUs.
///
/// Fails if the process may not use one of the CPUs. Call this before starting
/// a test or asking for the number of workers.
pub fn choose_layout(layout: CoreLayout) -> Result<()> {
    layout.check_allowed(&allowed_cpus())?;
    *CHOSEN.lock().unwrap() = Some(layout);
    Ok(())
}

/// CPUs of all tests that are running in this process.
static CLAIMED: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// The CPUs of one test. No other test of this process gets them until this is
/// dropped: two timer threads on the same CPU would starve each other.
pub struct CpuClaim {
    layout: CoreLayout,
    /// CPUs that share the physical core of the timer. No thread of a test runs
    /// on them, because it would slow the timer down.
    kept_free: Vec<usize>,
    topology: Topology,
    claimed: &'static Mutex<Vec<usize>>,
}

impl CpuClaim {
    /// Claim CPUs that the calling thread may use for a test with this many
    /// workers. Threads for which none are left are not pinned.
    ///
    /// Fails if a [chosen layout](choose_layout) has too few CPUs for that, or
    /// CPUs that are not available.
    pub fn new(num_workers: usize) -> Result<Self> {
        let allowed = allowed_cpus();
        let topology = Topology::of_this_machine(&allowed);
        let chosen = CHOSEN.lock().unwrap().clone();
        match chosen {
            None => Ok(Self::among(topology, num_workers, &CLAIMED)),
            Some(layout) => {
                let layout = layout.for_workers(num_workers)?;
                layout.check_allowed(&allowed)?;
                Self::exactly(topology, layout, &CLAIMED)
            }
        }
    }

    fn among(topology: Topology, num_workers: usize, claimed: &'static Mutex<Vec<usize>>) -> Self {
        let mut taken = claimed.lock().unwrap();
        let layout = CoreLayout::new(&topology.by_preference(&taken), num_workers);
        Self::register(topology, layout, claimed, &mut taken)
    }

    fn exactly(
        topology: Topology,
        layout: CoreLayout,
        claimed: &'static Mutex<Vec<usize>>,
    ) -> Result<Self> {
        let mut taken = claimed.lock().unwrap();
        let busy: Vec<_> = layout.cpus().filter(|cpu| taken.contains(cpu)).collect();
        if !busy.is_empty() {
            return Err(NetAnvilError::Config(format!(
                "cannot use the CPU layout {layout}: another test uses CPU {}",
                format_cpu_list(&busy)
            )));
        }
        Ok(Self::register(topology, layout, claimed, &mut taken))
    }

    fn register(
        topology: Topology,
        layout: CoreLayout,
        claimed: &'static Mutex<Vec<usize>>,
        taken: &mut Vec<usize>,
    ) -> Self {
        let mut kept_free = layout
            .timer
            .map_or(Vec::new(), |cpu| topology.core_of(cpu).to_vec());
        kept_free.retain(|&cpu| !taken.contains(&cpu) && !layout.cpus().any(|own| own == cpu));
        taken.extend(layout.cpus().chain(kept_free.iter().copied()));
        Self {
            layout,
            kept_free,
            topology,
            claimed,
        }
    }

    pub fn layout(&self) -> &CoreLayout {
        &self.layout
    }

    /// CPUs on which nothing else should run.
    pub fn hot_cpus(&self) -> Vec<usize> {
        let mut cpus = self.kept_free.clone();
        cpus.extend(self.layout.timer);
        cpus.extend(self.layout.workers.iter().flatten());
        cpus.sort_unstable();
        cpus
    }

    /// The layout and what it means on this machine, for people. One line for
    /// each group of close cores, and one for everything worth knowing.
    pub fn describe(&self) -> String {
        let Self {
            layout, topology, ..
        } = self;
        let mut text = format!("CPU layout: {layout}");
        let mut line = |line: std::fmt::Arguments| write!(text, "\n  {line}").unwrap();

        if let Some(reason) = &topology.unknown_because {
            line(format_args!(
                "the topology is unknown, so every CPU counts as a core: {reason}"
            ));
        }
        for domain in &topology.domains {
            let here = |cpu: &usize| domain.cores.iter().any(|core| core.contains(cpu));
            let mut roles = Vec::new();
            if let Some(cpu) = layout.timer.filter(here) {
                roles.push(format!("timer {cpu}"));
            }
            let workers: Vec<_> = layout
                .workers
                .iter()
                .copied()
                .flatten()
                .filter(here)
                .collect();
            if !workers.is_empty() {
                roles.push(format!("workers {}", format_cpu_list(&workers)));
            }
            if let Some(cpu) = layout.coordinator.filter(here) {
                roles.push(format!("coordinator {cpu}"));
            }
            if roles.is_empty() || topology.unknown_because.is_some() {
                continue;
            }
            let mut place = format!("node {}", domain.node);
            if let Some(package) = domain.package {
                write!(place, " of socket {package}").unwrap();
            }
            if !domain.has_l3 {
                place += " (L3 cache unknown)";
            } else {
                let mut cpus = domain.cores.concat();
                cpus.sort_unstable();
                let cpus = format_cpu_list(&cpus);
                place = format!("L3 cache of CPUs {cpus}, {place}");
            }
            line(format_args!("{place}: {}", roles.join(", ")));
        }

        if !self.kept_free.is_empty() {
            line(format_args!(
                "not used: {}, on the physical core of the timer",
                format_cpu_list(&self.kept_free)
            ));
        }
        let timer_core = layout.timer.map_or(&[][..], |cpu| topology.core_of(cpu));
        let workers = || layout.workers.iter().copied().flatten();
        let slowing: Vec<_> = workers().filter(|cpu| timer_core.contains(cpu)).collect();
        if !slowing.is_empty() {
            line(format_args!(
                "the timer shares its physical core with workers on {}, which makes requests late",
                format_cpu_list(&slowing)
            ));
        }
        if let Some(cpu) = layout.coordinator.filter(|cpu| timer_core.contains(cpu)) {
            line(format_args!(
                "the timer shares its physical core with the coordinator on {cpu}"
            ));
        }
        let shares = |cpu: &usize| {
            let core = topology.core_of(*cpu);
            workers().any(|other| other != *cpu && core.contains(&other))
        };
        let sharing = workers().filter(shares).count();
        if sharing > 0 {
            line(format_args!(
                "{sharing} of {} workers share a physical core with another one",
                layout.workers.len()
            ));
        }
        let unpinned = layout.workers.iter().filter(|cpu| cpu.is_none()).count();
        if unpinned > 0 {
            line(format_args!(
                "{unpinned} of {} workers have no CPU of their own",
                layout.workers.len()
            ));
        }
        text
    }
}

impl Drop for CpuClaim {
    fn drop(&mut self) {
        let mut claimed = self.claimed.lock().unwrap();
        claimed.retain(|cpu| {
            !self.kept_free.contains(cpu) && !self.layout.cpus().any(|own| own == *cpu)
        });
    }
}

/// How many I/O workers a test with `num_cores` in its configuration runs.
pub fn worker_count(num_cores: usize) -> usize {
    match num_cores {
        0 => default_worker_count(),
        n => n,
    }
}

/// How many I/O workers to run by default: those of the
/// [chosen layout](choose_layout), or one for each CPU that is not needed for
/// something else, see [`workers_for`].
pub fn default_worker_count() -> usize {
    if let Some(layout) = &*CHOSEN.lock().unwrap() {
        return layout.workers.len();
    }
    let workers = workers_for(&Topology::of_this_machine(&allowed_cpus()));
    if !SHIELDED.lock().unwrap().is_empty() {
        return workers;
    }
    // Also honours cgroup CPU quotas, but only sees the caller's affinity.
    let quota = std::thread::available_parallelism().map_or(1, |n| n.get());
    workers.min(quota.saturating_sub(2)).max(1)
}

/// The physical core of the timer is left to the timer, one CPU to the
/// coordinator, and each of the others gets a worker. That includes the second
/// threads of cores. They add less than a whole core does, but limits for
/// connections and requests in flight apply per worker: with one worker per
/// core, the same test would have half as many of them.
///
/// If the core of the timer is more than a quarter of the machine, it is too
/// much to give up. Then the coordinator, which is idle most of the time, runs
/// on it as well.
fn workers_for(topology: &Topology) -> usize {
    let cpus = topology.by_preference(&[]);
    let timer_core = cpus.first().map_or(0, |&cpu| topology.core_of(cpu).len());
    let for_timer = match timer_core * 4 <= cpus.len() {
        true => timer_core,
        false => 1,
    };
    cpus.len().saturating_sub(for_timer + 1).max(1)
}

/// Assignment of engine threads to CPUs. `None` leaves a thread unpinned,
/// because there are not enough CPUs for it to have its own.
///
/// As text: `timer=0:workers=1-6:coordinator=7`. The coordinator is optional.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreLayout {
    pub timer: Option<usize>,
    pub workers: Vec<Option<usize>>,
    /// Coordinator, control API and other housekeeping.
    pub coordinator: Option<usize>,
}

impl CoreLayout {
    /// Hand out `cpus` in order: timer, then workers, then coordinator.
    fn new(cpus: &[usize], num_workers: usize) -> Self {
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

    /// This layout with only the first workers.
    fn for_workers(mut self, num_workers: usize) -> Result<Self> {
        if num_workers > self.workers.len() {
            return Err(NetAnvilError::Config(format!(
                "the CPU layout {self} has CPUs for {} workers, not for {num_workers}",
                self.workers.len()
            )));
        }
        self.workers.truncate(num_workers);
        Ok(self)
    }

    fn check_allowed(&self, allowed: &[usize]) -> Result<()> {
        let missing: Vec<_> = self.cpus().filter(|cpu| !allowed.contains(cpu)).collect();
        if missing.is_empty() {
            return Ok(());
        }
        Err(NetAnvilError::Config(format!(
            "cannot use the CPU layout {self}: CPU {} is not among those that this process may \
             use ({})",
            format_cpu_list(&missing),
            format_cpu_list(allowed)
        )))
    }
}

impl std::fmt::Display for CoreLayout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let workers: Vec<_> = self.workers.iter().copied().flatten().collect();
        let threads = [
            ("timer", self.timer.as_slice()),
            ("workers", &workers),
            ("coordinator", self.coordinator.as_slice()),
        ];
        let threads = threads.iter().filter(|(_, cpus)| !cpus.is_empty());
        let threads: Vec<_> = threads
            .map(|(name, cpus)| format!("{name}={}", format_cpu_list(cpus)))
            .collect();
        match threads.is_empty() {
            true => f.write_str("no CPUs"),
            false => f.write_str(&threads.join(":")),
        }
    }
}

impl std::str::FromStr for CoreLayout {
    type Err = String;

    fn from_str(text: &str) -> std::result::Result<Self, String> {
        let (mut timer, mut workers, mut coordinator) = (None, None, None);
        for part in text.split(':') {
            let (name, cpus) = part
                .split_once('=')
                .ok_or_else(|| format!("expected NAME=CPUS, got '{part}'"))?;
            let list = parse_cpu_list(cpus)?;
            let place = match name.trim() {
                "timer" => &mut timer,
                "workers" => &mut workers,
                "coordinator" => &mut coordinator,
                name => {
                    return Err(format!(
                        "'{name}' is not one of timer, workers and coordinator"
                    ))
                }
            };
            if list.is_empty() || (name.trim() != "workers" && list.len() > 1) {
                return Err(format!("'{part}' has the wrong number of CPUs"));
            }
            if place.replace(list).is_some() {
                return Err(format!("{} is there twice", name.trim()));
            }
        }
        let timer = timer.ok_or("the CPU of the timer is missing")?;
        let workers = workers.ok_or("the CPUs of the workers are missing")?;
        let layout = Self {
            timer: Some(timer[0]),
            workers: workers.into_iter().map(Some).collect(),
            coordinator: coordinator.map(|cpus| cpus[0]),
        };
        let mut cpus: Vec<_> = layout.cpus().collect();
        cpus.sort_unstable();
        match cpus.windows(2).find(|pair| pair[0] == pair[1]) {
            Some(pair) => Err(format!("CPU {} has more than one thread", pair[0])),
            None => Ok(layout),
        }
    }
}

/// A set of CPUs in the format of the kernel. Not `cpu_set_t`, which ends at
/// CPU 1023.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct CpuSet(Vec<libc::c_ulong>);

#[cfg(any(target_os = "linux", test))]
impl CpuSet {
    const BITS: usize = libc::c_ulong::BITS as usize;
    /// Words of the largest mask we ask for, more than any kernel has.
    const MAX_WORDS: usize = (1 << 20) / Self::BITS;

    fn new(cpus: &[usize]) -> Self {
        let len = cpus.iter().max().map_or(1, |max| max / Self::BITS + 1);
        let mut words = vec![0; len];
        for cpu in cpus {
            words[cpu / Self::BITS] |= 1 << (cpu % Self::BITS);
        }
        Self(words)
    }

    /// Get a mask from a function that fails with `EINVAL` if there is not
    /// enough space for all CPUs that the kernel could have.
    fn read(mut get: impl FnMut(&mut [libc::c_ulong]) -> std::io::Result<()>) -> Option<Self> {
        let mut words = vec![0; 1024 / Self::BITS];
        loop {
            match get(&mut words) {
                Ok(()) => return Some(Self(words)),
                Err(e)
                    if e.raw_os_error() == Some(libc::EINVAL) && words.len() < Self::MAX_WORDS =>
                {
                    words = vec![0; words.len() * 2];
                }
                Err(_) => return None,
            }
        }
    }

    fn contains(&self, cpu: usize) -> bool {
        let word = self.0.get(cpu / Self::BITS);
        word.is_some_and(|word| word >> (cpu % Self::BITS) & 1 == 1)
    }

    fn cpus(&self) -> Vec<usize> {
        let all = 0..self.0.len() * Self::BITS;
        all.filter(|&cpu| self.contains(cpu)).collect()
    }
}

/// A thread's CPU affinity mask.
#[cfg(target_os = "linux")]
#[derive(Clone)]
struct Affinity(CpuSet);

#[cfg(target_os = "linux")]
impl Affinity {
    /// Affinity of the calling thread.
    fn current() -> Option<Self> {
        Self::of(0)
    }

    fn of(tid: libc::pid_t) -> Option<Self> {
        let set = CpuSet::read(|words| {
            // SAFETY: the pointer is valid for writing as many bytes. The type
            // is only a name for a bit mask whose size is the second argument.
            let rc = unsafe {
                libc::sched_getaffinity(
                    tid,
                    std::mem::size_of_val(words),
                    words.as_mut_ptr().cast::<libc::cpu_set_t>(),
                )
            };
            match rc {
                0 => Ok(()),
                _ => Err(std::io::Error::last_os_error()),
            }
        });
        set.map(Self)
    }

    /// Apply to the calling thread.
    fn apply(&self) -> bool {
        self.apply_to(0).is_ok()
    }

    fn apply_to(&self, tid: libc::pid_t) -> std::io::Result<()> {
        let words = &self.0 .0;
        // SAFETY: as above, for reading.
        let rc = unsafe {
            libc::sched_setaffinity(
                tid,
                std::mem::size_of_val(words.as_slice()),
                words.as_ptr().cast::<libc::cpu_set_t>(),
            )
        };
        match rc {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        }
    }
}

/// Pin the calling thread to one CPU. Returns whether that worked.
pub fn pin_current_thread(cpu: usize) -> bool {
    #[cfg(target_os = "linux")]
    return Affinity(CpuSet::new(&[cpu])).apply();
    #[cfg(not(target_os = "linux"))]
    core_affinity::set_for_current(core_affinity::CoreId { id: cpu })
}

/// Restores the calling thread's CPU affinity when dropped.
///
/// The engine runs its coordinator on the thread that called it, which must
/// not stay confined to one CPU afterwards.
pub struct AffinityGuard {
    #[cfg(target_os = "linux")]
    original: Option<Affinity>,
    /// Affinity belongs to a thread, so the guard must stay on it.
    _not_send: std::marker::PhantomData<*const ()>,
}

impl AffinityGuard {
    pub fn save() -> Self {
        Self {
            #[cfg(target_os = "linux")]
            original: Affinity::current(),
            _not_send: std::marker::PhantomData,
        }
    }
}

impl Drop for AffinityGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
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
    use std::fs;

    *SHIELDED.lock().unwrap() = hot_cores.to_vec();

    // Build the target CPU set (just the housekeeping core).
    let housekeeping = Affinity(CpuSet::new(&[housekeeping_core]));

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
            let Some(Affinity(current)) = Affinity::of(tid) else {
                continue; // EPERM or thread exited
            };
            let on_hot = hot_cores.iter().any(|&core| current.contains(core));
            if !on_hot {
                continue; // already off hot cores
            }

            // Migrate to housekeeping core.
            if housekeeping.apply_to(tid).is_ok() {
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
    let cpus = |pid| Affinity::of(pid).map_or(Vec::new(), |affinity| affinity.0.cpus());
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

/// Reset the calling thread's CPU affinity to all online CPUs.
#[cfg(target_os = "linux")]
fn reset_affinity() {
    const ONLINE: &str = "/sys/devices/system/cpu/online";
    let online = std::fs::read_to_string(ONLINE).map_err(|e| e.to_string());
    let online = match online.and_then(|list| parse_cpu_list(&list)) {
        Ok(cpus) => cpus,
        Err(e) => {
            tracing::warn!("cannot read {ONLINE}: {e}");
            return;
        }
    };
    match Affinity(CpuSet::new(&online)).apply_to(0) {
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
    use super::*;
    use crate::topology::fixtures;

    fn layout_of(machine: &fixtures::Machine, num_workers: usize) -> String {
        static CLAIMED: Mutex<Vec<usize>> = Mutex::new(Vec::new());
        // Not at the same time as another test.
        static TURN: Mutex<()> = Mutex::new(());
        let _turn = TURN.lock().unwrap();
        let claim = CpuClaim::among(machine.topology(), num_workers, &CLAIMED);
        claim.layout().to_string()
    }

    /// The layout with the default number of workers.
    fn default_layout(machine: &fixtures::Machine) -> String {
        layout_of(machine, workers_for(&machine.topology()))
    }

    #[test]
    fn the_timer_has_its_core_to_itself() {
        // CPU 8 is the other thread of CPU 0.
        assert_eq!(
            default_layout(&fixtures::monolithic()),
            "timer=0:workers=1-7,9-14:coordinator=15"
        );
        // CPU 1 is.
        assert_eq!(
            default_layout(&fixtures::adjacent()),
            "timer=0:workers=2,4,6,8,10,12,14,3,5,7,9,11,13:coordinator=15"
        );
        assert_eq!(
            default_layout(&fixtures::chiplets()),
            "timer=0:workers=1-31,33-62:coordinator=63"
        );
        // Nothing to keep free without second threads.
        assert_eq!(
            default_layout(&fixtures::two_sockets()),
            "timer=0:workers=1-14:coordinator=15"
        );
    }

    #[test]
    fn few_workers_get_whole_cores_close_to_the_timer() {
        assert_eq!(
            layout_of(&fixtures::chiplets(), 5),
            "timer=0:workers=1-5:coordinator=6"
        );
        assert_eq!(
            layout_of(&fixtures::adjacent(), 3),
            "timer=0:workers=2,4,6:coordinator=8"
        );
    }

    #[test]
    fn the_timer_shares_its_core_only_if_there_is_no_other_cpu() {
        let machine = fixtures::monolithic();
        // Rather with the coordinator than with a worker.
        assert_eq!(
            layout_of(&machine, 14),
            "timer=0:workers=1-7,9-15:coordinator=8"
        );
        assert_eq!(layout_of(&machine, 15), "timer=0:workers=1-7,9-15,8");
        assert_eq!(layout_of(&machine, 20), "timer=0:workers=1-7,9-15,8");
    }

    #[test]
    fn small_machines_have_as_many_workers_as_cpus_minus_two() {
        for machine in [fixtures::small, fixtures::virtual_machine] {
            for (cpus, workers) in [(1, 1), (2, 1), (4, 2)] {
                assert_eq!(workers_for(&machine(cpus).topology()), workers, "{cpus}");
            }
        }
        assert_eq!(layout_of(&fixtures::small(1), 1), "timer=0");
        assert_eq!(layout_of(&fixtures::small(2), 1), "timer=0:workers=1");
        assert_eq!(
            layout_of(&fixtures::small(4), 2),
            "timer=0:workers=2-3:coordinator=1"
        );
        assert_eq!(
            layout_of(&fixtures::virtual_machine(4), 2),
            "timer=0:workers=1-2:coordinator=3"
        );
    }

    #[test]
    fn default_number_of_workers_with_second_threads() {
        // Three cores: the timer's is a third of the machine.
        assert_eq!(workers_for(&fixtures::small(6).topology()), 4);
        // Four: a quarter.
        assert_eq!(workers_for(&fixtures::small(8).topology()), 5);
        assert_eq!(workers_for(&fixtures::monolithic().topology()), 13);
        assert_eq!(workers_for(&fixtures::two_sockets().topology()), 14);
    }

    #[test]
    fn an_unknown_topology_means_numeric_order() {
        static CLAIMED: Mutex<Vec<usize>> = Mutex::new(Vec::new());
        let topology = Topology {
            unknown_because: Some("no files".into()),
            ..Topology::flat(&[2, 3, 6, 7])
        };
        assert_eq!(workers_for(&topology), 2);
        let claim = CpuClaim::among(topology, 2, &CLAIMED);
        assert_eq!(
            claim.describe(),
            "CPU layout: timer=2:workers=3,6:coordinator=7\n  \
             the topology is unknown, so every CPU counts as a core: no files"
        );
    }

    #[test]
    fn isolated_cpus_lead_to_the_same_layout() {
        static CLAIMED: Mutex<Vec<usize>> = Mutex::new(Vec::new());
        for machine in [
            fixtures::chiplets(),
            fixtures::adjacent(),
            fixtures::small(4),
        ] {
            let dir = machine.write();
            for workers in 1..machine.cpus.len() {
                let layout = |cpus: &[usize]| {
                    let topology = Topology::read(dir.path(), cpus).unwrap();
                    let claim = CpuClaim::among(topology, workers, &CLAIMED);
                    (claim.layout().clone(), claim.hot_cpus())
                };
                let (before, mut left) = layout(&machine.cpus);
                left.extend(before.coordinator);
                assert_eq!(layout(&left).0, before);
            }
        }
    }

    #[test]
    fn descriptions_for_people() {
        static CLAIMED: Mutex<Vec<usize>> = Mutex::new(Vec::new());
        let describe = |machine: fixtures::Machine, workers| {
            CpuClaim::among(machine.topology(), workers, &CLAIMED).describe()
        };
        assert_eq!(
            describe(fixtures::chiplets(), 8),
            "CPU layout: timer=0:workers=1-8:coordinator=9\n  \
             L3 cache of CPUs 0-3,32-35, node 0 of socket 0: timer 0, workers 1-3\n  \
             L3 cache of CPUs 4-7,36-39, node 0 of socket 0: workers 4-7\n  \
             L3 cache of CPUs 8-11,40-43, node 1 of socket 0: workers 8, coordinator 9\n  \
             not used: 32, on the physical core of the timer"
        );
        assert_eq!(
            describe(fixtures::small(4), 2),
            "CPU layout: timer=0:workers=2-3:coordinator=1\n  \
             L3 cache of CPUs 0-3, node 0 of socket 0: timer 0, workers 2-3, coordinator 1\n  \
             the timer shares its physical core with the coordinator on 1\n  \
             2 of 2 workers share a physical core with another one"
        );
        assert_eq!(
            describe(fixtures::small(4), 5),
            "CPU layout: timer=0:workers=2-3,1\n  \
             L3 cache of CPUs 0-3, node 0 of socket 0: timer 0, workers 2-3,1\n  \
             the timer shares its physical core with workers on 1, which makes requests late\n  \
             2 of 5 workers share a physical core with another one\n  \
             2 of 5 workers have no CPU of their own"
        );
    }

    #[test]
    fn layouts_as_text() {
        let parse = |text: &str| text.parse::<CoreLayout>();
        for text in [
            "timer=0:workers=1-3,7,5:coordinator=8",
            "timer=1500:workers=0",
        ] {
            assert_eq!(parse(text).unwrap().to_string(), text);
        }
        let layout = parse("coordinator=9:workers=4,2:timer=3").unwrap();
        assert_eq!(layout.workers, [Some(4), Some(2)]);
        assert_eq!((layout.timer, layout.coordinator), (Some(3), Some(9)));

        for (text, expected) in [
            ("", "NAME=CPUS"),
            ("0-3", "NAME=CPUS"),
            ("timer=0", "workers are missing"),
            ("workers=1", "timer is missing"),
            ("timer=0:workers=", "wrong number"),
            ("timer=0-1:workers=2", "wrong number"),
            ("timer=0:workers=1:coordinator=2,3", "wrong number"),
            ("timer=0:workers=0-3", "CPU 0 has more than one"),
            ("timer=0:workers=1,1", "CPU 1 has more than one"),
            ("timer=0:workers=1:timer=2", "twice"),
            ("timer=0:workers=1:api=2", "'api' is not one of"),
            ("timer=0:workers=x", "'x' is not the number"),
        ] {
            let error = parse(text).unwrap_err();
            assert!(error.contains(expected), "{text}: {error}");
        }
    }

    #[test]
    fn a_chosen_layout_must_be_possible() {
        static CLAIMED: Mutex<Vec<usize>> = Mutex::new(Vec::new());
        let layout: CoreLayout = "timer=0:workers=1-3:coordinator=4".parse().unwrap();
        assert!(layout.check_allowed(&[0, 1, 2, 3, 4]).is_ok());
        let error = layout.check_allowed(&[0, 1, 4, 5]).unwrap_err().to_string();
        assert!(error.contains("CPU 2-3 is not among"), "{error}");

        let two = layout.clone().for_workers(2).unwrap();
        assert_eq!(two.to_string(), "timer=0:workers=1-2:coordinator=4");
        let error = layout.clone().for_workers(4).unwrap_err().to_string();
        assert!(error.contains("for 3 workers, not for 4"), "{error}");

        let topology = fixtures::monolithic().topology();
        let claim = |layout| CpuClaim::exactly(topology.clone(), layout, &CLAIMED);
        let first = claim(two).unwrap();
        assert_eq!(first.hot_cpus(), [0, 1, 2, 8]);
        let error = claim(layout.clone()).map(|_| ()).unwrap_err().to_string();
        assert!(error.contains("another test uses CPU 0,4,1-2"), "{error}");
        drop(first);
        assert!(claim(layout).is_ok());
    }

    #[test]
    fn sets_of_cpus_have_no_fixed_size() {
        let cpus = [0, 63, 64, 1023, 1024, 5000];
        let set = CpuSet::new(&cpus);
        assert_eq!(set.cpus(), cpus);
        assert!(!set.contains(1) && !set.contains(1 << 30));

        // A kernel built for 8192 CPUs.
        let kernel = |words: &mut [libc::c_ulong]| {
            if words.len() * CpuSet::BITS < 8192 {
                return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
            }
            words[..set.0.len()].copy_from_slice(&set.0);
            Ok(())
        };
        assert_eq!(CpuSet::read(kernel).unwrap().cpus(), cpus);
        let refuse = |errno| move |_: &mut [_]| Err(std::io::Error::from_raw_os_error(errno));
        assert_eq!(CpuSet::read(refuse(libc::EINVAL)), None);
        assert_eq!(CpuSet::read(refuse(libc::EPERM)), None);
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
            let init = Affinity::of(1).unwrap().0.cpus();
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
        let topology = Topology::flat(&[0, 1, 2, 3, 4]);
        let claim = |workers| CpuClaim::among(topology.clone(), workers, &CLAIMED);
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
    fn tests_that_run_at_the_same_time_do_not_share_the_core_of_a_timer() {
        static CLAIMED: Mutex<Vec<usize>> = Mutex::new(Vec::new());
        let topology = fixtures::monolithic().topology();
        let claim = |workers| CpuClaim::among(topology.clone(), workers, &CLAIMED);
        let first = claim(2);
        assert_eq!(
            first.layout().to_string(),
            "timer=0:workers=1-2:coordinator=3"
        );
        let second = claim(2);
        assert_eq!(
            second.layout().to_string(),
            "timer=4:workers=5-6:coordinator=7"
        );
        // CPUs 8 and 12 belong to the timers.
        let third = claim(5);
        assert_eq!(third.layout().to_string(), "timer=9:workers=10-11,13-15");
        drop((first, second, third));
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
