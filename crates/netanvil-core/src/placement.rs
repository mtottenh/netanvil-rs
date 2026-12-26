//! Which CPU each thread of a test runs on, see [`CpuClaim`].
//!
//! What the machine looks like is the business of `netanvil_topology`. This is
//! the policy: how many workers there are, who gets which CPU, and how tests in
//! the same process keep out of each other's way.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use netanvil_topology::{
    format_cpu_list, parse_cpu_list, Core, CoreKind, CoreKindId, CpuId, CpuSet, Topology,
};
use netanvil_types::{NetAnvilError, Result};

use crate::isolation;
use crate::leftover::THREAD_EXIT_TIMEOUT;

/// The layout for all tests of this process, if the user chose one.
static CHOSEN: Mutex<Option<CoreLayout>> = Mutex::new(None);

/// Use this layout for the tests of this process instead of one that follows
/// from the topology. A test with fewer workers uses the first of its CPUs.
///
/// Fails if the process may not use one of the CPUs. Call this before starting
/// a test or asking for the number of workers.
pub fn choose_layout(layout: CoreLayout) -> Result<()> {
    layout.check_allowed(&isolation::allowed_cpus())?;
    *CHOSEN.lock().unwrap() = Some(layout);
    Ok(())
}

/// Whether the user has [chosen the layout](choose_layout).
pub fn is_layout_chosen() -> bool {
    CHOSEN.lock().unwrap().is_some()
}

/// How many I/O workers a test with `cores` in its configuration runs.
pub fn worker_count(cores: usize) -> usize {
    match cores {
        0 => default_worker_count(),
        n => n,
    }
}

/// How many I/O workers to run by default: those of the
/// [chosen layout](choose_layout), or one for each CPU that is not needed for
/// something else, unless it is too slow.
pub fn default_worker_count() -> usize {
    if let Some(layout) = &*CHOSEN.lock().unwrap() {
        return layout.workers.len();
    }
    let workers = CpuPool::of_this_process().default_workers;
    if isolation::is_shielded() {
        return workers;
    }
    // Also honours cgroup CPU quotas, but only sees the caller's affinity.
    let quota = std::thread::available_parallelism().map_or(1, |n| n.get());
    workers.min(quota.saturating_sub(2)).max(1)
}

/// CPUs of all tests that are running in this process.
static CLAIMS: Claims = Claims::new();

struct Claims {
    claimed: Mutex<Claimed>,
    released: Condvar,
}

#[derive(Default)]
struct Claimed {
    cpus: CpuSet,
    /// Those of them that only threads of tests that have ended still use.
    left_behind: CpuSet,
}

impl Claims {
    const fn new() -> Self {
        Self {
            claimed: Mutex::new(Claimed {
                cpus: CpuSet::new(),
                left_behind: CpuSet::new(),
            }),
            released: Condvar::new(),
        }
    }
}

/// The CPUs of one test. No other test of this process gets them until this is
/// dropped: two timer threads on the same CPU would starve each other.
pub struct CpuClaim {
    pool: CpuPool,
    layout: CoreLayout,
    /// CPUs that share the physical core of the timer. No thread of a test runs
    /// on them, because it would slow the timer down.
    kept_free: CpuSet,
    claims: &'static Claims,
}

impl CpuClaim {
    /// Claim CPUs that the calling thread may use for a test with this many
    /// workers. Threads for which none are left are not pinned.
    ///
    /// Fails if a [chosen layout](choose_layout) has too few CPUs for that, or
    /// CPUs that are not available. Waits a moment for those of a test that has
    /// just ended.
    pub fn new(num_workers: usize) -> Result<Self> {
        let pool = CpuPool::of_this_process();
        let chosen = CHOSEN.lock().unwrap().clone();
        match chosen {
            None => Ok(Self::among(pool, num_workers, &CLAIMS)),
            Some(layout) => {
                let layout = layout.for_workers(num_workers)?;
                layout.check_allowed(&pool.usable)?;
                Self::exactly(pool, layout, &CLAIMS, THREAD_EXIT_TIMEOUT)
            }
        }
    }

    /// A claim on no CPU, for a test with this many workers whose threads are
    /// none of the system: those of a test on a simulated clock.
    pub(crate) fn of_no_cpus(num_workers: usize) -> Self {
        let layout = CoreLayout {
            timer: None,
            workers: vec![None; num_workers],
            coordinator: None,
        };
        Self {
            pool: CpuPool::of_this_process(),
            layout,
            kept_free: CpuSet::new(),
            claims: &CLAIMS,
        }
    }

    fn among(pool: CpuPool, num_workers: usize, claims: &'static Claims) -> Self {
        let mut claimed = claims.claimed.lock().unwrap();
        let layout = pool.layout(&claimed.cpus, num_workers);
        Self::register(pool, layout, claims, &mut claimed.cpus)
    }

    fn exactly(
        pool: CpuPool,
        layout: CoreLayout,
        claims: &'static Claims,
        patience: Duration,
    ) -> Result<Self> {
        let cpus = layout.cpus();
        let claimed = claims.claimed.lock().unwrap();
        // A test that is still running can take any time.
        let is_leaving = |claimed: &mut Claimed| {
            let busy = &cpus & &claimed.cpus;
            !busy.is_empty() && busy.is_subset(&claimed.left_behind)
        };
        #[allow(
            clippy::disallowed_methods,
            reason = "waits for threads of other tests, which are not on the clock of this one"
        )]
        let waited = claims
            .released
            .wait_timeout_while(claimed, patience, is_leaving);
        let mut claimed = waited.unwrap().0;
        let busy = &cpus & &claimed.cpus;
        if busy.is_empty() {
            return Ok(Self::register(pool, layout, claims, &mut claimed.cpus));
        }
        let problem = match busy.is_subset(&claimed.left_behind) {
            true => format!("threads of an earlier test still run on CPU {busy}"),
            false => format!("another test uses CPU {busy}"),
        };
        Err(NetAnvilError::Config(format!(
            "cannot use the CPU layout {layout}: {problem}"
        )))
    }

    fn register(
        pool: CpuPool,
        layout: CoreLayout,
        claims: &'static Claims,
        taken: &mut CpuSet,
    ) -> Self {
        *taken = &*taken | &layout.cpus();
        let timer_core = &pool.core_cpus(layout.timer) & &pool.usable;
        // A virtual machine whose CPUs all claim to be on one core would have none
        // left for another test.
        let kept_free = match pool.usable.is_subset(&timer_core) {
            true => CpuSet::new(),
            false => &timer_core - taken,
        };
        *taken = &*taken | &kept_free;
        Self {
            pool,
            layout,
            kept_free,
            claims,
        }
    }

    /// The test has ended. Threads that hold on to this claim are only late, so
    /// that it makes sense to wait for them.
    pub(crate) fn test_ended(&self) {
        let mut claimed = self.claims.claimed.lock().unwrap();
        claimed.left_behind = &(&claimed.left_behind | &self.layout.cpus()) | &self.kept_free;
    }

    pub fn layout(&self) -> &CoreLayout {
        &self.layout
    }

    /// CPUs on which nothing else should run: those of the workers, and the whole
    /// physical core of the timer unless the coordinator is there.
    pub fn hot_cpus(&self) -> CpuSet {
        let timer_core = &self.pool.core_cpus(self.layout.timer) & &self.pool.usable;
        let coordinator = self.layout.coordinator.into_iter().collect();
        &(&self.layout.worker_cpus() | &timer_core) - &coordinator
    }

    /// The layout and what it means on this machine, for people. One line for
    /// each group of close cores, and one for everything worth knowing.
    pub fn describe(&self) -> String {
        let topology = &self.pool.topology;
        let mut lines = vec![format!("CPU layout: {}", self.layout)];
        let problems = topology.problems().iter();
        lines.extend(problems.map(|problem| format!("topology: {problem}")));
        if !topology.knows_siblings() {
            lines.push("every CPU counts as a physical core".into());
        }
        self.describe_places(&mut lines);
        self.describe_kinds(&mut lines);
        self.describe_shared_cores(&mut lines);
        let unpinned = self.layout.workers.iter().filter(|cpu| cpu.is_none());
        let (unpinned, workers) = (unpinned.count(), self.layout.workers.len());
        if unpinned > 0 {
            lines.push(format!(
                "{unpinned} of {workers} workers have no CPU of their own"
            ));
        }
        if self.layout.coordinator.is_none() {
            lines.push("the coordinator has no CPU of its own and can run on any".into());
        }
        lines.join("\n  ")
    }

    /// Which threads are close to each other.
    fn describe_places(&self, lines: &mut Vec<String>) {
        let topology = &self.pool.topology;
        let mut places = BTreeMap::new();
        for core in topology.cores() {
            let place = (core.last_level_cache, core.numa_domain, core.package);
            let cpus: &mut CpuSet = places.entry(place).or_default();
            *cpus = &*cpus | &core.cpus;
        }
        for ((cache, numa_domain, package), cpus) in places {
            let roles = self.layout.roles().into_iter();
            let here = roles.filter_map(|(role, threads)| {
                let threads = threads.into_iter().filter(|&cpu| cpus.contains(cpu));
                let threads: Vec<_> = threads.collect();
                (!threads.is_empty()).then(|| format!("{role} {}", format_cpu_list(&threads)))
            });
            let here: Vec<_> = here.collect();
            if here.is_empty() {
                continue;
            }
            let mut caches = topology.last_level_caches().iter();
            let mut place = match caches.find(|other| Some(other.id) == cache) {
                Some(cache) => format!("L{} cache of CPUs {}", cache.level, cache.cpus),
                None => format!("CPUs {cpus} (caches unknown)"),
            };
            if let Some(id) = numa_domain {
                place += &format!(", NUMA domain {id}");
            }
            if let Some(id) = package {
                place += &format!(", socket {id}");
            }
            lines.push(format!("{place}: {}", here.join(", ")));
        }
    }

    /// What it means that some cores are slower than others.
    fn describe_kinds(&self, lines: &mut Vec<String>) {
        let kinds = self.pool.topology.core_kinds();
        let [fastest, _, ..] = kinds else {
            return;
        };
        let name = |kind: &CoreKind| kind_name(kind, kinds.len());
        let cores = |kind: &CoreKind| format!("{} cores: {}", name(kind), kind.cpus);
        lines.push(kinds.iter().map(cores).collect::<Vec<_>>().join(", "));

        let is_fast = |cpu: &CpuId| fastest.cpus.contains(*cpu);
        if !self.layout.timer.iter().all(is_fast) {
            lines.push(format!(
                "the timer is not on one of the {} cores, so requests are more likely to be late",
                name(fastest)
            ));
        }
        let workers = self.layout.worker_cpus();
        let is_used = |kind: &&CoreKind| !(&kind.cpus & &workers).is_empty();
        if kinds.iter().filter(is_used).count() > 1 {
            let mut line = "workers run on different kinds of cores: the slowest one sets the \
                            limit, because all get the same share of the rate"
                .to_string();
            let first = self
                .layout
                .workers
                .iter()
                .flatten()
                .take_while(|cpu| is_fast(cpu));
            let first = first.count();
            if first > 0 {
                line += &format!(". --cores {first} keeps to {} cores", name(fastest));
            }
            lines.push(line);
        }
        // For those who miss some of the workers that they expected.
        let CpuPool {
            default_workers,
            too_slow,
            ..
        } = &self.pool;
        let is_default = self.layout.workers.len() == *default_workers;
        if is_default && !too_slow.is_empty() && (too_slow & &workers).is_empty() {
            lines.push(format!(
                "no workers on CPUs {too_slow} by default: the slowest worker sets the limit for \
                 all, and these would lower it too much"
            ));
        }
    }

    /// Which threads slow each other down.
    fn describe_shared_cores(&self, lines: &mut Vec<String>) {
        let Self {
            pool,
            layout,
            kept_free,
            ..
        } = self;
        if !kept_free.is_empty() {
            lines.push(format!(
                "not used: {kept_free}, on the physical core of the timer"
            ));
        }
        let timer_core = pool.core_cpus(layout.timer);
        let foreign = &timer_core - &pool.usable;
        if !foreign.is_empty() {
            lines.push(format!(
                "the physical core of the timer also has CPUs that this process may not use: \
                 {foreign}. What others run there makes requests late"
            ));
        }
        let workers = layout.worker_cpus();
        let slowing = &timer_core & &workers;
        if !slowing.is_empty() {
            lines.push(format!(
                "the timer shares its physical core with workers on {slowing}, which makes \
                 requests late"
            ));
        }
        if let Some(cpu) = layout.coordinator.filter(|cpu| timer_core.contains(*cpu)) {
            lines.push(format!(
                "the timer shares its physical core with the coordinator on {cpu}"
            ));
        }
        let shares = |cpu: &CpuId| (&pool.core_cpus(Some(*cpu)) & &workers).len() > 1;
        let sharing = workers.iter().filter(shares).count();
        if sharing > 0 {
            lines.push(format!(
                "{sharing} of {} workers share a physical core with another one",
                layout.workers.len()
            ));
        }
    }
}

impl Drop for CpuClaim {
    fn drop(&mut self) {
        let ours = &self.layout.cpus() | &self.kept_free;
        let mut claimed = self.claims.claimed.lock().unwrap();
        claimed.cpus = &claimed.cpus - &ours;
        claimed.left_behind = &claimed.left_behind - &ours;
        self.claims.released.notify_all();
    }
}

/// What people call a kind of core on a machine with so many.
fn kind_name(kind: &CoreKind, kinds: usize) -> String {
    match (kind.id, kinds) {
        (CoreKindId(0), 2 | 3) => "performance".into(),
        (CoreKindId(1), 2 | 3) => "efficiency".into(),
        (CoreKindId(2), 3) => "low-power".into(),
        (CoreKindId(id), _) => format!("kind {id}"),
    }
}

/// The CPUs that this process may use, and what is known about them.
#[derive(Debug, Clone)]
struct CpuPool {
    topology: Topology,
    usable: CpuSet,
    default_workers: usize,
    /// These get no workers by default.
    too_slow: CpuSet,
}

impl CpuPool {
    fn of_this_process() -> Self {
        Self::new(Topology::detect(), isolation::allowed_cpus())
    }

    /// Decides on the default number of workers.
    ///
    /// The physical core of the timer is left to the timer, one CPU to the
    /// coordinator, and each of the others gets a worker. That includes the second
    /// threads of cores. They add less than a whole core does, but limits for
    /// connections and requests in flight apply per worker: with one worker per
    /// core, the same test would have half as many of them.
    ///
    /// If the core of the timer is more than a quarter of the machine, it is too
    /// much to give up. Then the coordinator, which is idle most of the time, runs
    /// on it as well.
    ///
    /// All workers get the same share of the rate, so the slowest one sets the
    /// limit for all. A few very slow cores are better left out: 18 workers of
    /// speed 38 can do more than 19 of speed 25.
    fn new(topology: Topology, usable: CpuSet) -> Self {
        let mut pool = Self {
            topology,
            usable,
            default_workers: 1,
            too_slow: CpuSet::new(),
        };
        let Some(timer_core) = pool.timer_core(&CpuSet::new()) else {
            return pool;
        };
        let total = pool.usable.len();
        let others = &pool.usable - &timer_core.cpus;
        let for_timer = match pool.can_leave_to_timer(&timer_core.cpus) {
            true => total - others.len(),
            false => 1,
        };
        let on_all = total.saturating_sub(for_timer + 1).max(1);

        let mut best = (0, on_all, CpuSet::new());
        let mut so_far = CpuSet::new();
        for (kind, speed) in pool.speeds() {
            so_far = &so_far | &kind.cpus;
            let slower = &pool.usable - &so_far;
            let workers = match slower.is_empty() {
                true => on_all,
                // The coordinator gets a slower one.
                false => (&others & &so_far).len(),
            };
            let limit = workers as u64 * u64::from(speed);
            if limit >= best.0 {
                best = (limit, workers, slower);
            }
        }
        (_, pool.default_workers, pool.too_slow) = best;
        pool
    }

    /// Whether the timer can have this core for itself: not if it is more than a
    /// quarter of the machine.
    fn can_leave_to_timer(&self, core: &CpuSet) -> bool {
        (core & &self.usable).len() * 4 <= self.usable.len()
    }

    /// The kinds of cores, the fastest first, with a figure to compare them.
    /// Empty if there is none.
    fn speeds(&self) -> Vec<(&CoreKind, u32)> {
        let kinds = self.topology.core_kinds();
        let capacities: Option<Vec<_>> = kinds.iter().map(|kind| kind.capacity).collect();
        // The kernel does not always use them: then all are the same.
        let capacities = capacities.filter(|all| all.iter().any(|one| *one != all[0]));
        let frequencies = || kinds.iter().map(|kind| kind.max_mhz).collect();
        let speeds = capacities.or_else(frequencies).unwrap_or_default();
        kinds.iter().zip(speeds).collect()
    }

    /// Assign CPUs that no other test has.
    fn layout(&self, claimed: &CpuSet, num_workers: usize) -> CoreLayout {
        let mut cpus = self.by_preference(claimed).into_iter();
        let timer = cpus.next();
        let workers = (0..num_workers).map(|_| cpus.next()).collect();
        // It is idle most of the time. A slow core will do, but not that of the
        // timer.
        let timer_core = self.core_cpus(timer);
        let coordinator =
            cpus.min_by_key(|&cpu| (timer_core.contains(cpu), Reverse(self.kind(cpu))));
        CoreLayout {
            timer,
            workers,
            coordinator,
        }
    }

    /// The CPUs that no other test has, in the order in which this one should use
    /// them.
    ///
    /// The first is for the timer. Then come the other cores, the fastest ones
    /// first, and among these the closest ones. Their second threads follow only
    /// after that: a CPU that shares its core with a busy one is worth less than a
    /// core that is slower or far away. Then come cores that are too slow, and
    /// the other threads of the timer's own core are the last.
    fn by_preference(&self, claimed: &CpuSet) -> Vec<CpuId> {
        let free = &self.usable - claimed;
        if !self.topology.knows_siblings() {
            // The best guess: most machines number the second threads last. Other
            // facts could lead to two threads on a core, but a fast one is worth it.
            let mut cpus: Vec<_> = free.iter().collect();
            cpus.sort_by_key(|&cpu| (self.too_slow.contains(cpu), self.kind(cpu)));
            return cpus;
        }
        let Some(home) = self.timer_core(claimed) else {
            return Vec::new();
        };
        let mut cpus = Vec::new();
        for core in self.topology.cores() {
            let busy = (&core.cpus & claimed).len();
            for (n, cpu) in (&core.cpus & &free).iter().enumerate() {
                let group = match core.id == home.id {
                    true if n == 0 => 0,
                    true => 3,
                    false if self.too_slow.contains(cpu) => 2,
                    false => 1,
                };
                let distance = self.distance(home, core);
                cpus.push((group, busy + n, core.kind, distance, core.id, cpu));
            }
        }
        cpus.sort_unstable();
        cpus.into_iter().map(|(.., cpu)| cpu).collect()
    }

    /// The best core for the timer: one that no other test uses, then of the
    /// fastest kind, then without CPUs that only others may use. Among those, it is
    /// the one with most unused cores around it, which are good for workers.
    fn timer_core(&self, claimed: &CpuSet) -> Option<&Core> {
        let free = &self.usable - claimed;
        let cores = self.topology.cores().iter();
        let cores: Vec<_> = cores
            .filter(|core| !(&core.cpus & &free).is_empty())
            .collect();
        if !self.topology.knows_siblings() {
            // As in `by_preference`.
            return cores.into_iter().min_by_key(|core| core.kind);
        }
        let is_used = |core: &Core| !(&core.cpus & claimed).is_empty();
        let unused = || cores.iter().copied().filter(|core| !is_used(core));
        let on_same_cache = neighbours(unused(), |core| core.last_level_cache);
        let in_same_domain = neighbours(unused(), |core| core.numa_domain);
        // The first of the best ones.
        cores.iter().copied().min_by_key(|core| {
            (
                is_used(core),
                core.kind,
                !core.cpus.is_subset(&self.usable),
                Reverse(on_same_cache(core)),
                Reverse(in_same_domain(core)),
            )
        })
    }

    /// How far a core is from that of the timer: whether it is on another cache,
    /// then the distance of the NUMA domains, then whether it is in another socket.
    /// What is not known counts as far.
    fn distance(&self, home: &Core, core: &Core) -> (bool, u32, bool) {
        let domains = home.numa_domain.zip(core.numa_domain);
        let numa = domains.and_then(|(from, to)| self.topology.numa_distance(from, to));
        let (cache, package) = (home.last_level_cache, home.package);
        (
            cache.is_none() || cache != core.last_level_cache,
            numa.unwrap_or(u32::MAX),
            package.is_none() || package != core.package,
        )
    }

    fn kind(&self, cpu: CpuId) -> Option<CoreKindId> {
        self.topology.core_of(cpu)?.kind
    }

    /// All CPUs on the physical core of this one, whether usable or not.
    fn core_cpus(&self, cpu: Option<CpuId>) -> CpuSet {
        let core = cpu.and_then(|cpu| self.topology.core_of(cpu));
        core.map(|core| core.cpus.clone()).unwrap_or_default()
    }
}

/// Counts for each core how many of these are of the same kind and in the same
/// place. If the place is not known, there are none.
fn neighbours<'a, T: Ord>(
    cores: impl Iterator<Item = &'a Core>,
    place: fn(&Core) -> Option<T>,
) -> impl Fn(&Core) -> usize {
    let mut counts = BTreeMap::new();
    for core in cores {
        if let Some(place) = place(core) {
            *counts.entry((core.kind, place)).or_insert(0) += 1;
        }
    }
    move |core| {
        let place = place(core).map(|place| (core.kind, place));
        place
            .and_then(|place| counts.get(&place).copied())
            .unwrap_or(0)
    }
}

/// Assignment of engine threads to CPUs. `None` leaves a thread unpinned,
/// because there are not enough CPUs for it to have its own.
///
/// As text: `timer=0:workers=1-6:coordinator=7`. The coordinator is optional.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreLayout {
    pub timer: Option<CpuId>,
    pub workers: Vec<Option<CpuId>>,
    /// Coordinator, control API and other housekeeping.
    pub coordinator: Option<CpuId>,
}

impl CoreLayout {
    /// The threads that have a CPU, by what they do.
    fn roles(&self) -> Vec<(&'static str, Vec<CpuId>)> {
        let roles: [(_, Vec<_>); 3] = [
            ("timer", self.timer.into_iter().collect()),
            ("workers", self.workers.iter().copied().flatten().collect()),
            ("coordinator", self.coordinator.into_iter().collect()),
        ];
        let used = roles.into_iter().filter(|(_, cpus)| !cpus.is_empty());
        used.collect()
    }

    fn worker_cpus(&self) -> CpuSet {
        self.workers.iter().copied().flatten().collect()
    }

    fn cpus(&self) -> CpuSet {
        let others = self.timer.into_iter().chain(self.coordinator);
        &self.worker_cpus() | &others.collect()
    }

    /// This layout with only the first workers.
    fn for_workers(mut self, num_workers: usize) -> Result<Self> {
        if num_workers > self.workers.len() {
            return Err(NetAnvilError::Config(format!(
                "the CPU layout {self} only has CPUs for {} of {num_workers} workers",
                self.workers.len()
            )));
        }
        self.workers.truncate(num_workers);
        Ok(self)
    }

    fn check_allowed(&self, allowed: &CpuSet) -> Result<()> {
        let missing = &self.cpus() - allowed;
        match missing.is_empty() {
            true => Ok(()),
            false => Err(NetAnvilError::Config(format!(
                "cannot use the CPU layout {self}: CPU {missing} is not among those that this \
                 process may use ({allowed})"
            ))),
        }
    }
}

impl std::fmt::Display for CoreLayout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let roles = self.roles().into_iter();
        let roles = roles.map(|(role, cpus)| format!("{role}={}", format_cpu_list(&cpus)));
        let roles: Vec<_> = roles.collect();
        match roles.is_empty() {
            true => f.write_str("no CPUs"),
            false => f.write_str(&roles.join(":")),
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
            let list = parse_cpu_list(cpus).map_err(|e| e.to_string())?;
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
        let mut cpus: Vec<_> = layout
            .roles()
            .into_iter()
            .flat_map(|(_, cpus)| cpus)
            .collect();
        cpus.sort_unstable();
        match cpus.windows(2).find(|pair| pair[0] == pair[1]) {
            Some(pair) => Err(format!("CPU {} has more than one thread", pair[0])),
            None => Ok(layout),
        }
    }
}

#[cfg(test)]
mod tests {
    use netanvil_topology::testing::{cpus, Machine};

    use super::*;

    /// For tests that must not see the claims of others.
    fn no_claims() -> &'static Claims {
        Box::leak(Box::new(Claims::new()))
    }

    fn is_unused(claims: &Claims) -> bool {
        let claimed = claims.claimed.lock().unwrap();
        claimed.cpus.is_empty() && claimed.left_behind.is_empty()
    }

    fn pool(machine: &Machine) -> CpuPool {
        let topology = machine.topology();
        let all = topology.cpus().clone();
        CpuPool::new(topology, all)
    }

    fn pool_of(machine: &Machine, usable: &str) -> CpuPool {
        CpuPool::new(machine.topology(), cpus(usable))
    }

    fn layout(pool: &CpuPool, num_workers: usize) -> String {
        pool.layout(&CpuSet::new(), num_workers).to_string()
    }

    fn default_layout(pool: &CpuPool) -> String {
        layout(pool, pool.default_workers)
    }

    #[test]
    fn workers_are_close_to_the_timer_and_have_whole_cores() {
        // Same cache, NUMA domain, socket, the other socket, and then the second
        // threads.
        let epyc = pool(&Machine::epyc_7451());
        assert_eq!(layout(&epyc, 8), "timer=0:workers=1-8:coordinator=9");
        assert_eq!(
            default_layout(&epyc),
            "timer=0:workers=1-47,49-94:coordinator=95"
        );
        // The NUMA domain of the timer has only 10 cores, but there is another one
        // on the same cache: 2, 6 and so on.
        let xeon = pool(&Machine::xeon_gold_6230());
        assert_eq!(
            layout(&xeon, 8),
            "timer=0:workers=4,8,12,16,20,24,28,32:coordinator=36"
        );
        assert_eq!(
            layout(&xeon, 21),
            "timer=0:workers=4,8,12,16,20,24,28,32,36,\
             2,6,10,14,18,22,26,30,34,38,1,3:coordinator=5"
        );
        assert_eq!(xeon.default_workers, 77);
        // The timer is where most cores are free, in NUMA domain 1. From there, it
        // is not as far to 0 as to 2 and 3.
        let kunpeng = pool_of(&Machine::kunpeng_920(), "10-127");
        assert_eq!(
            default_layout(&kunpeng),
            "timer=32:workers=33-63,10-31,64-126:coordinator=127"
        );
        // From 2, it is 3, then 1, then 0.
        let kunpeng = pool_of(&Machine::kunpeng_920(), "10-31,40-127");
        assert_eq!(
            default_layout(&kunpeng),
            "timer=64:workers=65-127,40-63,10-30:coordinator=31"
        );
        // Without second threads, nothing has to be kept free.
        let small = pool(&Machine::simple(8));
        assert_eq!(default_layout(&small), "timer=0:workers=1-6:coordinator=7");
        let small = pool(&Machine::with_siblings(16));
        assert_eq!(
            default_layout(&small),
            "timer=0:workers=2,4,6,8,10,12,14,3,5,7,9,11,13:coordinator=15"
        );
    }

    #[test]
    fn close_is_the_same_cache_then_the_numa_domain_then_the_socket() {
        // The timer goes where most cores are free. The second cache has 3 of
        // them, the first one 2.
        let epyc = Machine::epyc_7451;
        let pool = pool_of(&epyc(), "1-5,49-53");
        assert_eq!(
            default_layout(&pool),
            "timer=3:workers=4-5,1-2,52-53,49:coordinator=50"
        );
        // All caches have 3, but there are two of them in NUMA domain 1.
        let pool = pool_of(&epyc(), "0-2,6-11,48-50,54-59");
        assert_eq!(layout(&pool, 8), "timer=6:workers=7-11,0-2:coordinator=55");
        // If the memory of both sockets is interleaved, there is one NUMA domain.
        let interleaved = Machine {
            numa_domain: Some(|_| 0),
            ..epyc()
        };
        let pool = pool_of(&interleaved, "19-20,24-29,67-68,72-77");
        assert_eq!(
            layout(&pool, 7),
            "timer=24:workers=25-29,19-20:coordinator=73"
        );
    }

    #[test]
    fn fast_cores_come_first() {
        // CPUs 4 to 8 are fast. The caches have 2 and 3 of them.
        let mixed = pool(&Machine {
            last_level_cache: Some(|cpu| (3, usize::from(cpu >= 6))),
            max_mhz: Some(|cpu| if (4..=8).contains(&cpu) { 4000 } else { 3000 }),
            ..Machine::simple(10)
        });
        assert_eq!(
            default_layout(&mixed),
            "timer=6:workers=7-8,4-5,9,0-2:coordinator=3"
        );

        let laptop = pool(&Machine::core_i7_1370p());
        assert_eq!(
            layout(&laptop, 5),
            "timer=0:workers=2,4,6,8,10:coordinator=12"
        );
        // The coordinator does not need a fast core, even if one is left.
        assert_eq!(layout(&laptop, 3), "timer=0:workers=2,4,6:coordinator=12");
        // For a worker, a slow core is better than half of a fast one.
        assert_eq!(
            layout(&laptop, 8),
            "timer=0:workers=2,4,6,8,10,12-14:coordinator=15"
        );
        assert_eq!(
            default_layout(&laptop),
            "timer=0:workers=2,4,6,8,10,12-19,3,5,7,9:coordinator=11"
        );

        // The two low-power cores would slow the others down.
        let laptop = pool(&Machine::core_ultra_7_155h());
        assert_eq!(laptop.too_slow, cpus("20-21"));
        assert_eq!(
            default_layout(&laptop),
            "timer=0:workers=2,4,6,8,10,12-19,3,5,7,9,11:coordinator=20"
        );
        assert_eq!(
            layout(&laptop, 19),
            "timer=0:workers=2,4,6,8,10,12-19,3,5,7,9,11,20:coordinator=21"
        );
        // 21 compact and large cores can do more than 6 large ones.
        let laptop = pool(&Machine::ryzen_ai_9_hx_370());
        assert_eq!(laptop.default_workers, 21);
        assert_eq!(
            layout(&laptop, 6),
            "timer=0:workers=2,4,6,8,10,12:coordinator=14"
        );

        // Leaving out second threads must not send the timer to a slow core.
        let laptop = pool_of(&Machine::core_i7_1370p(), "0,2,4,6,8,10,12-19");
        assert_eq!(
            default_layout(&laptop),
            "timer=0:workers=2,4,6,8,10,12-18:coordinator=19"
        );
        // Nothing but slow ones.
        let laptop = pool_of(&Machine::core_i7_1370p(), "12-19");
        assert_eq!(
            default_layout(&laptop),
            "timer=12:workers=13-18:coordinator=19"
        );
    }

    /// A machine with two kinds of 4 cores, which nothing but this tells apart.
    fn two_kinds(capacity: Option<fn(usize) -> u32>, max_mhz: Option<fn(usize) -> u32>) -> CpuPool {
        pool(&Machine {
            capacity,
            max_mhz,
            hybrid_list: Some(|cpu| Some(if cpu < 4 { "cpu_core" } else { "cpu_atom" })),
            ..Machine::simple(8)
        })
    }

    #[test]
    fn slow_cores_get_workers_if_that_raises_the_limit() {
        // Either 3 on fast cores or 6 on all. The timer has one.
        for (pool, workers) in [
            (two_kinds(Some(|cpu| [1000, 510][cpu / 4]), None), 6),
            (two_kinds(Some(|cpu| [1000, 500][cpu / 4]), None), 6),
            (two_kinds(Some(|cpu| [1000, 490][cpu / 4]), None), 3),
            (two_kinds(None, Some(|cpu| [4000, 2100][cpu / 4])), 6),
            (two_kinds(None, Some(|cpu| [4000, 1900][cpu / 4])), 3),
            // The capacity counts for more, unless it is the same for all.
            (
                two_kinds(
                    Some(|cpu| [1000, 510][cpu / 4]),
                    Some(|cpu| [4000, 1900][cpu / 4]),
                ),
                6,
            ),
            (
                two_kinds(Some(|_| 1024), Some(|cpu| [4000, 1900][cpu / 4])),
                3,
            ),
            // Nothing says how much slower they are.
            (two_kinds(None, None), 6),
            (two_kinds(Some(|_| 1024), None), 6),
        ] {
            assert_eq!(pool.default_workers, workers, "{:?}", pool.speeds());
            let left_out = if workers == 3 { "4-7" } else { "" };
            assert_eq!(pool.too_slow, cpus(left_out));
        }
    }

    #[test]
    fn the_timer_shares_its_core_only_if_there_is_no_other_cpu() {
        let pool = pool(&Machine::with_siblings(16));
        // Rather with the coordinator than with a worker.
        assert_eq!(
            layout(&pool, 14),
            "timer=0:workers=2,4,6,8,10,12,14,3,5,7,9,11,13,15:coordinator=1"
        );
        let all = "timer=0:workers=2,4,6,8,10,12,14,3,5,7,9,11,13,15,1";
        assert_eq!(layout(&pool, 15), all);
        assert_eq!(layout(&pool, 20), all);

        // Another test uses the fast cores, 0 to 5. The coordinator takes half of
        // one of them rather than the rest of the slow core.
        let pool = self::pool(&Machine {
            max_mhz: Some(|cpu| if cpu < 6 { 4000 } else { 2000 }),
            ..Machine::with_siblings(8)
        });
        let layout = pool.layout(&cpus("0-2,4"), 1);
        assert_eq!(layout.to_string(), "timer=6:workers=3:coordinator=5");
    }

    #[test]
    fn small_machines_have_as_many_workers_as_cpus_minus_two() {
        for machine in [Machine::with_siblings, Machine::simple] {
            for (cpus, workers) in [(1, 1), (2, 1), (4, 2)] {
                assert_eq!(pool(&machine(cpus)).default_workers, workers, "{cpus}");
            }
        }
        for (cpus, workers, expected) in [
            (1, 1, "timer=0"),
            (2, 1, "timer=0:workers=1"),
            (4, 2, "timer=0:workers=2-3:coordinator=1"),
        ] {
            let pool = pool(&Machine::with_siblings(cpus));
            assert_eq!(layout(&pool, workers), expected);
        }
        // The core of the timer is a third of the machine, a quarter, an eighth.
        for (cpus, workers) in [(6, 4), (8, 5), (16, 13)] {
            let pool = pool(&Machine::with_siblings(cpus));
            assert_eq!(pool.default_workers, workers, "{cpus}");
        }
    }

    #[test]
    fn numeric_order_if_nothing_else_is_known() {
        // Every CPU claims to be a processor of its own.
        for machine in [Machine::simple, Machine::virtual_machine] {
            for n in 1..=8 {
                let expected: Vec<_> = (0..n).map(CpuId).collect();
                let order = pool(&machine(n)).by_preference(&CpuSet::new());
                assert_eq!(order, expected);
            }
        }

        // Siblings are n and n + 40. If that is not known, the other facts could
        // lead to two workers on a core.
        let files = Machine::xeon_gold_6230().write();
        files.write("devices/system/cpu/cpu5/topology/core_cpus_list", "?");
        let topology = files.topology(&cpus("0-79"));
        let pool = CpuPool::new(topology, cpus("2,3,35,42,43"));
        assert_eq!(
            default_layout(&pool),
            "timer=2:workers=3,35,42:coordinator=43"
        );
        let claim = CpuClaim::among(pool, 3, no_claims());
        let text = claim.describe();
        assert!(text.contains("\n  topology: "), "{text}");
        assert!(text.contains("core_cpus_list: '?' is not"), "{text}");
        let expected = "\n  every CPU counts as a physical core\n";
        assert!(text.contains(expected), "{text}");
    }

    #[test]
    fn fast_cores_come_first_even_if_siblings_are_not_known() {
        let without_siblings_of = |cpu: usize, machine: Machine| {
            let files = machine.write();
            let list = format!("devices/system/cpu/cpu{cpu}/topology/core_cpus_list");
            files.write(&list, "?");
            let pool = |usable: &str| CpuPool::new(files.topology(&cpus(usable)), cpus(usable));
            pool("0-7")
        };
        // Like many ARM chips, with the slow cores first.
        let arm = |capacity| {
            let machine = Machine {
                capacity: Some(capacity),
                ..Machine::simple(8)
            };
            without_siblings_of(2, machine)
        };
        let pool = arm(|cpu| if cpu < 4 { 600 } else { 1024 });
        assert_eq!(
            default_layout(&pool),
            "timer=4:workers=5-7,0-2:coordinator=3"
        );
        let pool = arm(|cpu| if cpu < 4 { 250 } else { 1024 });
        assert_eq!(default_layout(&pool), "timer=4:workers=5-7:coordinator=0");
        assert_eq!(pool.too_slow, cpus("0-3"));
        let claimed = pool.layout(&cpus("4-6"), 2);
        assert_eq!(claimed.to_string(), "timer=7:workers=0-1:coordinator=2");
    }

    #[test]
    fn a_core_that_is_shared_with_others_is_not_the_first_choice_for_the_timer() {
        // CPUs 1, 5 and 7 belong to somebody else.
        let machine = Machine::with_siblings(8);
        let pool = pool_of(&machine, "0,2-3,4,6");
        assert_eq!(layout(&pool, 2), "timer=2:workers=0,4:coordinator=6");
        let claim = CpuClaim::among(pool, 2, no_claims());
        assert!(!claim.describe().contains("may not use"));

        // No choice.
        let pool = pool_of(&machine, "0,2,4,6");
        assert_eq!(layout(&pool, 2), "timer=0:workers=2,4:coordinator=6");
        let text = CpuClaim::among(pool, 2, no_claims()).describe();
        let expected = "CPUs that this process may not use: 1. ";
        assert!(text.contains(expected), "{text}");
    }

    fn machines() -> Vec<Machine> {
        vec![
            Machine::epyc_7451(),
            Machine::xeon_gold_6230(),
            Machine::kunpeng_920(),
            Machine::core_i7_1370p(),
            Machine::core_ultra_7_155h(),
            Machine::ryzen_ai_9_hx_370(),
            Machine::virtual_machine(6),
            Machine::with_siblings(8),
            Machine::with_siblings(4),
            Machine::simple(5),
            // The last two cores are too slow, and have two threads as well.
            Machine {
                max_mhz: Some(|cpu| if cpu < 12 { 4000 } else { 1000 }),
                ..Machine::with_siblings(16)
            },
        ]
    }

    /// An arbitrary part of these CPUs, the same in every run.
    fn part_of(cpus: &CpuSet, seed: &mut u64) -> CpuSet {
        // From one in eight to all.
        let share = xorshift(seed) % 8 + 1;
        cpus.iter().filter(|_| xorshift(seed) % 8 < share).collect()
    }

    fn xorshift(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    #[test]
    fn any_layout_is_sound() {
        let mut seed = 1;
        for machine in machines() {
            let topology = machine.topology();
            let core_of = |cpu| topology.core_of(cpu).unwrap();
            for _ in 0..60 {
                let usable = part_of(topology.cpus(), &mut seed);
                let claimed = part_of(topology.cpus(), &mut seed);
                let pool = CpuPool::new(topology.clone(), usable.clone());
                let free = &usable - &claimed;
                for num_workers in [1, 2, 5, pool.default_workers, 200] {
                    let layout = pool.layout(&claimed, num_workers);
                    let context = format!("{layout} for {num_workers} among {free}");
                    let used = layout.cpus();
                    assert!(used.is_subset(&free), "{context}");
                    // None twice, and none left over that a thread needs.
                    let threads: usize = layout.roles().iter().map(|(_, cpus)| cpus.len()).sum();
                    assert_eq!(threads, used.len(), "{context}");
                    assert_eq!(layout.workers.len(), num_workers);
                    assert_eq!(threads, free.len().min(num_workers + 2), "{context}");

                    let Some(timer) = layout.timer else {
                        continue;
                    };
                    let home = core_of(timer);
                    // Nothing runs beside the timer if there is space elsewhere.
                    let elsewhere = &(&free - &used) - &home.cpus;
                    let on_its_core = (&home.cpus & &used).len();
                    assert!(elsewhere.is_empty() || on_its_core == 1, "{context}");
                    // No other core would do for the timer that is faster.
                    let better = |cpu: CpuId| {
                        let core = core_of(cpu);
                        core.kind < home.kind && (&core.cpus & &claimed).is_empty()
                    };
                    assert!(!free.iter().any(better), "{context}");
                }

                // Only cores that are too slow can lead to fewer workers.
                let timer = pool.layout(&CpuSet::new(), 1).timer;
                let own = (&pool.core_cpus(timer) & &usable).len();
                let own = if own * 4 > usable.len() { 1 } else { own };
                let expected = usable.len().saturating_sub(own + 1).max(1);
                match pool.too_slow.is_empty() {
                    true => assert_eq!(pool.default_workers, expected),
                    false => assert!(pool.default_workers <= expected),
                }
            }
        }
    }

    /// `--isolate-cpus` leaves only the CPUs of a layout to a process, and tests
    /// have to find the same layout again.
    #[test]
    fn isolated_cpus_lead_to_the_same_layout() {
        for machine in machines() {
            let topology = machine.topology();
            for workers in 1..machine.cpus.len() {
                let layout = |usable: &CpuSet| {
                    let pool = CpuPool::new(topology.clone(), usable.clone());
                    CpuClaim::among(pool, workers, no_claims())
                };
                let before = layout(topology.cpus());
                let left = &before.hot_cpus() | &before.layout().cpus();
                assert_eq!(layout(&left).layout(), before.layout());
            }
        }
    }

    #[test]
    fn descriptions_for_people() {
        let describe = |machine: Machine, workers| {
            CpuClaim::among(pool(&machine), workers, no_claims()).describe()
        };
        assert_eq!(
            describe(Machine::epyc_7451(), 8),
            "CPU layout: timer=0:workers=1-8:coordinator=9\n  \
             L3 cache of CPUs 0-2,48-50, NUMA domain 0, socket 0: timer 0, workers 1-2\n  \
             L3 cache of CPUs 3-5,51-53, NUMA domain 0, socket 0: workers 3-5\n  \
             L3 cache of CPUs 6-8,54-56, NUMA domain 1, socket 0: workers 6-8\n  \
             L3 cache of CPUs 9-11,57-59, NUMA domain 1, socket 0: coordinator 9\n  \
             not used: 48, on the physical core of the timer"
        );
        assert_eq!(
            describe(Machine::core_ultra_7_155h(), 18),
            "CPU layout: timer=0:workers=2,4,6,8,10,12-19,3,5,7,9,11:coordinator=20\n  \
             L3 cache of CPUs 0-19, NUMA domain 0, socket 0: \
             timer 0, workers 2,4,6,8,10,12-19,3,5,7,9,11\n  \
             L2 cache of CPUs 20-21, NUMA domain 0, socket 0: coordinator 20\n  \
             performance cores: 0-11, efficiency cores: 12-19, low-power cores: 20-21\n  \
             workers run on different kinds of cores: the slowest one sets the limit, because all \
             get the same share of the rate. --cores 5 keeps to performance cores\n  \
             no workers on CPUs 20-21 by default: the slowest worker sets the limit for all, and \
             these would lower it too much\n  \
             not used: 1, on the physical core of the timer\n  \
             10 of 18 workers share a physical core with another one"
        );
        assert_eq!(
            describe(Machine::with_siblings(4), 5),
            "CPU layout: timer=0:workers=2-3,1\n  \
             L3 cache of CPUs 0-3, NUMA domain 0, socket 0: timer 0, workers 2-3,1\n  \
             the timer shares its physical core with workers on 1, which makes requests late\n  \
             2 of 5 workers share a physical core with another one\n  \
             2 of 5 workers have no CPU of their own\n  \
             the coordinator has no CPU of its own and can run on any"
        );
        let text = describe(Machine::with_siblings(4), 2);
        let expected = "\n  the timer shares its physical core with the coordinator on 1\n";
        assert!(text.contains(expected), "{text}");

        let silent = Machine {
            last_level_cache: None,
            numa_domain: None,
            package: None,
            ..Machine::simple(3)
        };
        assert_eq!(
            describe(silent, 1),
            "CPU layout: timer=0:workers=1:coordinator=2\n  \
             CPUs 0-2 (caches unknown): timer 0, workers 1, coordinator 2"
        );

        // Nobody misses workers that they did not ask for.
        let text = describe(Machine::core_ultra_7_155h(), 5);
        assert!(!text.contains("by default"), "{text}");
        assert!(!text.contains("different kinds"), "{text}");

        // The fast cores are for others.
        let pool = pool_of(&Machine::core_i7_1370p(), "12-19");
        let text = CpuClaim::among(pool, 6, no_claims()).describe();
        let expected = "\n  the timer is not on one of the performance cores, so";
        assert!(text.contains(expected), "{text}");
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
        assert_eq!(layout.workers, [4, 2].map(|cpu| Some(CpuId(cpu))));
        assert_eq!(
            (layout.timer, layout.coordinator),
            (Some(CpuId(3)), Some(CpuId(9)))
        );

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
        let layout: CoreLayout = "timer=0:workers=2-4:coordinator=6".parse().unwrap();
        assert!(layout.check_allowed(&cpus("0,2-4,6")).is_ok());
        let error = layout
            .check_allowed(&cpus("0,2,5-6"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("CPU 3-4 is not among"), "{error}");

        let two = layout.clone().for_workers(2).unwrap();
        assert_eq!(two.to_string(), "timer=0:workers=2-3:coordinator=6");
        let error = layout.clone().for_workers(4).unwrap_err().to_string();
        assert!(error.contains("for 3 of 4 workers"), "{error}");

        let claims = no_claims();
        let pool = pool(&Machine::with_siblings(8));
        let claim = |layout| CpuClaim::exactly(pool.clone(), layout, claims, Duration::ZERO);
        let first = claim(two).unwrap();
        // CPU 1 is beside the timer.
        assert_eq!(first.hot_cpus(), cpus("0-3"));
        let error = claim(layout.clone()).map(|_| ()).unwrap_err().to_string();
        assert!(error.contains("another test uses CPU 0,2-3,6"), "{error}");
        drop(first);
        let text = claim(layout).unwrap().describe();
        assert!(!text.contains("coordinator has no"), "{text}");
        let layout = "timer=0:workers=2".parse().unwrap();
        let text = claim(layout).unwrap().describe();
        let expected = "\n  the coordinator has no CPU of its own";
        assert!(text.contains(expected), "{text}");
    }

    #[test]
    fn a_chosen_layout_waits_for_threads_of_the_test_before() {
        let claims = no_claims();
        let pool = pool(&Machine::simple(4));
        let claim = |patience| {
            let layout = "timer=0:workers=1".parse().unwrap();
            CpuClaim::exactly(pool.clone(), layout, claims, patience)
        };
        let forever = Duration::from_secs(20);
        let error = |patience| claim(patience).map(|_| ()).unwrap_err().to_string();

        let first = claim(Duration::ZERO).unwrap();
        // There is no point in waiting for a test that is running.
        assert!(error(forever).contains("another test uses CPU 0-1"));
        first.test_ended();
        let stuck = error(Duration::from_millis(1));
        let expected = "threads of an earlier test still run on CPU 0-1";
        assert!(stuck.contains(expected), "{stuck}");

        let late = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(first);
        });
        // The next one is a running test again.
        let second = claim(forever).unwrap();
        assert!(error(forever).contains("another test uses"));
        late.join().unwrap();
        drop(second);
        assert!(is_unused(claims));
    }

    /// Some virtual machines have all CPUs on one core.
    #[test]
    fn a_core_that_is_the_whole_machine_is_not_kept_free() {
        let claims = no_claims();
        let pool = pool(&Machine {
            core: |_| 0,
            ..Machine::simple(6)
        });
        let claim = || CpuClaim::among(pool.clone(), 1, claims);
        let (first, second) = (claim(), claim());
        let layouts = [&first, &second].map(|claim| claim.layout().to_string());
        assert_eq!(
            layouts,
            [
                "timer=0:workers=1:coordinator=2",
                "timer=3:workers=4:coordinator=5"
            ]
        );
        // Still nothing for other programs.
        assert_eq!(first.hot_cpus(), cpus("0-1,3-5"));
    }

    #[test]
    fn two_timers_are_never_on_one_core_of_several() {
        for (cpus, expected) in [
            // Not on CPU 1, although it is a third of the machine that is unused.
            (6, "timer=3:workers=5"),
            // Threads that are not pinned can go wherever there is time left.
            (4, "no CPUs"),
        ] {
            let claims = no_claims();
            let pool = pool(&Machine::with_siblings(cpus));
            let claim = || CpuClaim::among(pool.clone(), 1, claims);
            let (_first, second) = (claim(), claim());
            assert_eq!(second.layout().to_string(), expected, "{cpus}");
        }
    }

    #[test]
    fn tests_that_run_at_the_same_time_do_not_share_cpus() {
        let claims = no_claims();
        let pool = pool(&Machine::simple(5));
        let claim = |workers| CpuClaim::among(pool.clone(), workers, claims);
        let layout = |claim: &CpuClaim| claim.layout().to_string();
        let first = claim(1);
        assert_eq!(layout(&first), "timer=0:workers=1:coordinator=2");
        let second = claim(2);
        assert_eq!(layout(&second), "timer=3:workers=4");
        assert_eq!(second.layout().workers, [Some(CpuId(4)), None]);
        let third = claim(1);
        assert_eq!(layout(&third), "no CPUs");
        drop(third);
        drop(first);
        assert_eq!(layout(&claim(1)), "timer=0:workers=1:coordinator=2");
        drop(second);
        assert!(is_unused(claims));
    }

    #[test]
    fn tests_that_run_at_the_same_time_keep_off_each_others_cores() {
        let claims = no_claims();
        let pool = pool(&Machine::with_siblings(16));
        let claim = |workers| CpuClaim::among(pool.clone(), workers, claims);
        let layout = |claim: &CpuClaim| claim.layout().to_string();
        let first = claim(2);
        assert_eq!(layout(&first), "timer=0:workers=2,4:coordinator=6");
        let second = claim(2);
        assert_eq!(layout(&second), "timer=8:workers=10,12:coordinator=14");
        // The siblings of the timers are not available.
        let third = claim(5);
        assert_eq!(layout(&third), "timer=3:workers=5,7,11,13,15");
        drop((first, second, third));
        assert!(is_unused(claims));

        // Another cache rather than the rest of one that is in use.
        let claims = no_claims();
        let pool = self::pool(&Machine::epyc_7451());
        let first = CpuClaim::among(pool.clone(), 2, claims);
        assert_eq!(layout(&first), "timer=0:workers=1-2:coordinator=3");
        let second = CpuClaim::among(pool, 3, claims);
        assert_eq!(layout(&second), "timer=6:workers=7-9:coordinator=10");
    }
}
