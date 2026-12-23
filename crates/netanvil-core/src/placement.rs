//! Which CPU each thread of a test runs on, see [`CpuClaim`].
//!
//! What the machine looks like is the business of `netanvil_topology`. This is
//! the policy: how many workers there are, who gets which CPU, and how tests in
//! the same process keep out of each other's way.

use std::cmp::Reverse;
use std::fmt::Write;
use std::sync::Mutex;

use netanvil_topology::{
    format_cpu_list, parse_cpu_list, Core, CpuId, CpuSet, Domain, Topology, L3,
};
use netanvil_types::{NetAnvilError, Result};

use crate::isolation;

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

/// CPUs of all tests that are running in this process.
static CLAIMED: Mutex<Vec<CpuId>> = Mutex::new(Vec::new());

/// The CPUs of one test. No other test of this process gets them until this is
/// dropped: two timer threads on the same CPU would starve each other.
pub struct CpuClaim {
    layout: CoreLayout,
    /// CPUs that share the physical core of the timer. No thread of a test runs
    /// on them, because it would slow the timer down.
    kept_free: Vec<CpuId>,
    topology: Topology,
    claimed: &'static Mutex<Vec<CpuId>>,
}

impl CpuClaim {
    /// Claim CPUs that the calling thread may use for a test with this many
    /// workers. Threads for which none are left are not pinned.
    ///
    /// Fails if a [chosen layout](choose_layout) has too few CPUs for that, or
    /// CPUs that are not available.
    pub fn new(num_workers: usize) -> Result<Self> {
        let allowed = isolation::allowed_cpus();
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

    fn among(topology: Topology, num_workers: usize, claimed: &'static Mutex<Vec<CpuId>>) -> Self {
        let mut taken = claimed.lock().unwrap();
        let layout = CoreLayout::new(&by_preference(&topology, &taken), num_workers);
        Self::register(topology, layout, claimed, &mut taken)
    }

    fn exactly(
        topology: Topology,
        layout: CoreLayout,
        claimed: &'static Mutex<Vec<CpuId>>,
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
        claimed: &'static Mutex<Vec<CpuId>>,
        taken: &mut Vec<CpuId>,
    ) -> Self {
        let timer_core = layout.timer.and_then(|cpu| topology.core_mates(cpu));
        let mut kept_free: Vec<_> = timer_core.unwrap_or_default().iter().collect();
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
    pub fn hot_cpus(&self) -> Vec<CpuId> {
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

        for problem in topology.problems() {
            line(format_args!("unknown topology: {problem}"));
        }
        if !knows_cores(topology) {
            line(format_args!("every CPU counts as a physical core"));
        }
        for domain in topology.domains() {
            let here = |cpu: &CpuId| domain.cores.iter().any(|core| core.cpus.contains(cpu));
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
            if roles.is_empty() {
                continue;
            }
            let cpus = domain
                .cores
                .iter()
                .flat_map(|core| core.cpus.iter().copied());
            let cpus = cpus.collect::<CpuSet>();
            let mut place = match domain.l3 {
                L3::SharedFrom(_) => format!("L3 cache of CPUs {cpus}"),
                L3::Absent => format!("CPUs {cpus} (no L3 cache)"),
                L3::Unknown => format!("CPUs {cpus} (L3 cache unknown)"),
            };
            if let Some(node) = domain.node {
                write!(place, ", node {node}").unwrap();
            }
            if let Some(package) = domain.package {
                write!(place, ", socket {package}").unwrap();
            }
            line(format_args!("{place}: {}", roles.join(", ")));
        }

        if !self.kept_free.is_empty() {
            line(format_args!(
                "not used: {}, on the physical core of the timer",
                format_cpu_list(&self.kept_free)
            ));
        }
        let domains = topology.domains();
        let mut cores = domains.iter().flat_map(|domain| &domain.cores);
        let timer_core =
            cores.find(|core| layout.timer.is_some_and(|cpu| core.cpus.contains(&cpu)));
        let outside = timer_core.and_then(|core| core.outside.as_ref());
        if let Some(cpus) = outside.filter(|cpus| !cpus.is_empty()) {
            line(format_args!(
                "the physical core of the timer also has CPUs that this process may not use: \
                 {cpus}. What others run there makes requests late"
            ));
        }
        let mates = |cpu| topology.core_mates(cpu).unwrap_or_default();
        let timer_core = layout.timer.map(mates).unwrap_or_default();
        let workers = || layout.workers.iter().copied().flatten();
        let slowing: Vec<_> = workers().filter(|cpu| timer_core.contains(*cpu)).collect();
        if !slowing.is_empty() {
            line(format_args!(
                "the timer shares its physical core with workers on {}, which makes requests late",
                format_cpu_list(&slowing)
            ));
        }
        if let Some(cpu) = layout.coordinator.filter(|cpu| timer_core.contains(*cpu)) {
            line(format_args!(
                "the timer shares its physical core with the coordinator on {cpu}"
            ));
        }
        let shares = |cpu: &CpuId| {
            let core = mates(*cpu);
            workers().any(|other| other != *cpu && core.contains(other))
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
    let workers = workers_for(&Topology::of_this_machine(&isolation::allowed_cpus()));
    if isolation::is_shielded() {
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
    let cpus = by_preference(topology, &[]);
    let timer_core = cpus.first().and_then(|&cpu| topology.core_mates(cpu));
    let timer_core = timer_core.map_or(1, |core| core.len());
    let for_timer = match timer_core * 4 <= cpus.len() {
        true => timer_core,
        false => 1,
    };
    cpus.len().saturating_sub(for_timer + 1).max(1)
}

/// Whether it is known which CPUs are threads of one physical core.
fn knows_cores(topology: &Topology) -> bool {
    topology.cpus().all(|cpu| cpu.core.is_some())
}

/// The CPUs that are not taken, in the order in which the threads of a test
/// should get them.
///
/// The first is for the timer: on a core that nobody uses, preferably one that
/// has no CPUs for others only, in the domain that has most unused cores. Then
/// come the other cores, the closest ones first. Their second threads follow only
/// after that: a CPU that shares its core with a busy one is worth much less than
/// a core far away. The other threads of the timer's own core come last.
///
/// Without knowing the cores, all that would be pointless: numeric order.
fn by_preference(topology: &Topology, taken: &[CpuId]) -> Vec<CpuId> {
    let is_free = |cpu: &CpuId| !taken.contains(cpu);
    if !knows_cores(topology) {
        return topology.cpus().map(|cpu| cpu.id).filter(is_free).collect();
    }
    let domains = topology.domains();
    let is_unused = |core: &Core| core.cpus.iter().all(is_free);
    let unused_cores = |domain: &Domain| domain.cores.iter().filter(|core| is_unused(core)).count();
    let is_ours = |core: &Core| core.outside.as_ref().is_some_and(CpuSet::is_empty);
    let timer = domains
        .iter()
        .flat_map(|domain| domain.cores.iter().map(move |core| (domain, core)))
        .filter(|(_, core)| core.cpus.iter().any(is_free))
        // The first of the best ones.
        .min_by_key(|(domain, core)| {
            (
                !is_unused(core),
                !is_ours(core),
                Reverse(unused_cores(domain)),
            )
        });
    let Some((home, timer_core)) = timer else {
        return Vec::new();
    };

    let mut others = Vec::new();
    for (index, domain) in domains.iter().enumerate() {
        let distance = match domain {
            _ if domain == home => 0,
            _ if domain.package != home.package => 3,
            _ if domain.node != home.node => 2,
            _ => 1,
        };
        for core in &domain.cores {
            let busy = core.cpus.iter().filter(|cpu| !is_free(cpu)).count();
            let free = core.cpus.iter().copied().filter(is_free);
            for (n, cpu) in free.enumerate() {
                let with_timer = core == timer_core;
                others.push((with_timer, busy + n, distance, index, cpu));
            }
        }
    }
    others.sort_unstable();
    let mut cpus: Vec<_> = others.into_iter().map(|(.., cpu)| cpu).collect();
    // The timer has the first of its core, which is the best one in there.
    if let Some(position) = cpus.iter().position(|cpu| timer_core.cpus.contains(cpu)) {
        cpus[..=position].rotate_right(1);
    }
    cpus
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
    /// Hand out `cpus` in order: timer, then workers, then coordinator.
    fn new(cpus: &[CpuId], num_workers: usize) -> Self {
        let mut cpus = cpus.iter().copied();
        Self {
            timer: cpus.next(),
            workers: (0..num_workers).map(|_| cpus.next()).collect(),
            coordinator: cpus.next(),
        }
    }

    fn cpus(&self) -> impl Iterator<Item = CpuId> + '_ {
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

    fn check_allowed(&self, allowed: &CpuSet) -> Result<()> {
        let missing: Vec<_> = self.cpus().filter(|cpu| !allowed.contains(*cpu)).collect();
        if missing.is_empty() {
            return Ok(());
        }
        Err(NetAnvilError::Config(format!(
            "cannot use the CPU layout {self}: CPU {} is not among those that this process may \
             use ({})",
            format_cpu_list(&missing),
            allowed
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
        let mut cpus: Vec<_> = layout.cpus().collect();
        cpus.sort_unstable();
        match cpus.windows(2).find(|pair| pair[0] == pair[1]) {
            Some(pair) => Err(format!("CPU {} has more than one thread", pair[0])),
            None => Ok(layout),
        }
    }
}

#[cfg(test)]
mod tests {
    use netanvil_topology::testing::{set, Machine};
    use netanvil_topology::Sysfs;

    use super::*;

    fn list(text: &str) -> Vec<CpuId> {
        parse_cpu_list(text).unwrap()
    }

    fn preference(topology: &Topology) -> String {
        format_cpu_list(&by_preference(topology, &[]))
    }

    #[test]
    fn preference_with_chiplets() {
        // Complex, node, socket, the other socket; then the second threads.
        assert_eq!(preference(&Machine::chiplets().topology()), "0-31,33-63,32",);
        // From a complex in the middle.
        let usable = &[0, 1, 2, 4, 5, 6, 8, 9, 10, 11, 12, 13, 14, 16, 17, 18];
        assert_eq!(
            preference(&Machine::chiplets().topology_of(usable)),
            "8-14,0-2,4-6,16-18"
        );
    }

    #[test]
    fn preference_on_one_chip() {
        assert_eq!(preference(&Machine::monolithic().topology()), "0-7,9-15,8");
        assert_eq!(
            preference(&Machine::adjacent_threads(16).topology()),
            "0,2,4,6,8,10,12,14,3,5,7,9,11,13,15,1"
        );
    }

    #[test]
    fn preference_with_two_sockets() {
        assert_eq!(preference(&Machine::two_sockets().topology()), "0-15");
        let usable = &(5..16).collect::<Vec<_>>();
        assert_eq!(
            preference(&Machine::two_sockets().topology_of(usable)),
            "8-15,5-7"
        );
    }

    #[test]
    fn a_flat_virtual_machine_keeps_the_numeric_order() {
        for n in 1..=8 {
            let topology = Machine::flat(n).topology();
            let expected: Vec<_> = (0..n).map(CpuId).collect();
            assert_eq!(by_preference(&topology, &[]), expected);
        }
    }

    #[test]
    fn cores_that_are_in_use_come_later() {
        let topology = Machine::chiplets().topology();
        // A test with 5 workers, whose timer keeps CPU 32 free.
        let taken = list("0-6,32");
        let cpus = by_preference(&topology, &taken);
        // A complex of its own, the rest of that node, the other node.
        assert_eq!(format_cpu_list(&cpus[..9]), "8-15,7");
        // The threads that share a core with the other test are last but the
        // one that shares it with the timer.
        assert_eq!(cpus.last(), Some(&CpuId(40)));
        assert_eq!(cpus.len(), 64 - 8);

        assert_eq!(by_preference(&topology, &list("0-63")), []);
        // Nothing but second threads.
        let cpus = by_preference(&topology, &list("0-31"));
        assert_eq!(format_cpu_list(&cpus), "32-63");
    }
    fn layout_of(machine: &Machine, num_workers: usize) -> String {
        static CLAIMED: Mutex<Vec<CpuId>> = Mutex::new(Vec::new());
        // Not at the same time as another test.
        static TURN: Mutex<()> = Mutex::new(());
        let _turn = TURN.lock().unwrap();
        let claim = CpuClaim::among(machine.topology(), num_workers, &CLAIMED);
        claim.layout().to_string()
    }

    /// The layout with the default number of workers.
    fn default_layout(machine: &Machine) -> String {
        layout_of(machine, workers_for(&machine.topology()))
    }

    #[test]
    fn the_timer_has_its_core_to_itself() {
        // CPU 8 is the other thread of CPU 0.
        assert_eq!(
            default_layout(&Machine::monolithic()),
            "timer=0:workers=1-7,9-14:coordinator=15"
        );
        // CPU 1 is.
        assert_eq!(
            default_layout(&Machine::adjacent_threads(16)),
            "timer=0:workers=2,4,6,8,10,12,14,3,5,7,9,11,13:coordinator=15"
        );
        assert_eq!(
            default_layout(&Machine::chiplets()),
            "timer=0:workers=1-31,33-62:coordinator=63"
        );
        // Nothing to keep free without second threads.
        assert_eq!(
            default_layout(&Machine::two_sockets()),
            "timer=0:workers=1-14:coordinator=15"
        );
    }

    #[test]
    fn few_workers_get_whole_cores_close_to_the_timer() {
        assert_eq!(
            layout_of(&Machine::chiplets(), 5),
            "timer=0:workers=1-5:coordinator=6"
        );
        assert_eq!(
            layout_of(&Machine::adjacent_threads(16), 3),
            "timer=0:workers=2,4,6:coordinator=8"
        );
    }

    #[test]
    fn the_timer_shares_its_core_only_if_there_is_no_other_cpu() {
        let machine = Machine::monolithic();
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
        for machine in [Machine::adjacent_threads, Machine::flat] {
            for (cpus, workers) in [(1, 1), (2, 1), (4, 2)] {
                assert_eq!(workers_for(&machine(cpus).topology()), workers, "{cpus}");
            }
        }
        assert_eq!(layout_of(&Machine::adjacent_threads(1), 1), "timer=0");
        assert_eq!(
            layout_of(&Machine::adjacent_threads(2), 1),
            "timer=0:workers=1"
        );
        assert_eq!(
            layout_of(&Machine::adjacent_threads(4), 2),
            "timer=0:workers=2-3:coordinator=1"
        );
        assert_eq!(
            layout_of(&Machine::flat(4), 2),
            "timer=0:workers=1-2:coordinator=3"
        );
    }

    #[test]
    fn default_number_of_workers_with_second_threads() {
        // Three cores: the timer's is a third of the machine.
        assert_eq!(workers_for(&Machine::adjacent_threads(6).topology()), 4);
        // Four: a quarter.
        assert_eq!(workers_for(&Machine::adjacent_threads(8).topology()), 5);
        assert_eq!(workers_for(&Machine::monolithic().topology()), 13);
        assert_eq!(workers_for(&Machine::two_sockets().topology()), 14);
    }

    #[test]
    fn an_unknown_topology_means_numeric_order() {
        static CLAIMED: Mutex<Vec<CpuId>> = Mutex::new(Vec::new());
        let files = Machine::chiplets().write();
        files.write("cpu/cpu35/topology/core_cpus_list", "?");
        let topology = files.sysfs().topology(&set(&[2, 3, 35, 40]));
        assert_eq!(workers_for(&topology), 2);
        let claim = CpuClaim::among(topology, 2, &CLAIMED);
        let text = claim.describe();
        let start = "CPU layout: timer=2:workers=3,35:coordinator=40\n  unknown topology: ";
        assert!(text.starts_with(start), "{text}");
        let expected = "\n  every CPU counts as a physical core\n";
        assert!(text.contains(expected), "{text}");

        let nothing = Sysfs::at("/nonexistent").topology(&set(&[1, 3]));
        drop(claim);
        let claim = CpuClaim::among(nothing, 1, &CLAIMED);
        let text = claim.describe();
        assert!(
            text.starts_with("CPU layout: timer=1:workers=3\n"),
            "{text}"
        );
        let expected = "\n  CPUs 1,3 (L3 cache unknown): timer 1, workers 3";
        assert!(text.contains(expected), "{text}");
    }

    #[test]
    fn a_core_that_is_shared_with_others_is_not_the_first_choice_for_the_timer() {
        static CLAIMED: Mutex<Vec<CpuId>> = Mutex::new(Vec::new());
        // CPUs 8-10 belong to somebody else.
        let topology = Machine::monolithic().topology_of(&[0, 1, 2, 3, 11]);
        let claim = CpuClaim::among(topology, 2, &CLAIMED);
        assert_eq!(
            claim.layout().to_string(),
            "timer=3:workers=0-1:coordinator=2"
        );
        assert!(!claim.describe().contains("may not use"));
        drop(claim);

        // No choice: like taskset -c 0-7.
        let topology = Machine::monolithic().topology_of(&[0, 1, 2, 3, 4, 5, 6, 7]);
        let claim = CpuClaim::among(topology, 6, &CLAIMED);
        assert_eq!(
            claim.layout().to_string(),
            "timer=0:workers=1-6:coordinator=7"
        );
        let text = claim.describe();
        assert!(
            text.contains("CPUs that this process may not use: 8."),
            "{text}"
        );
    }

    #[test]
    fn isolated_cpus_lead_to_the_same_layout() {
        static CLAIMED: Mutex<Vec<CpuId>> = Mutex::new(Vec::new());
        for machine in [
            Machine::chiplets(),
            Machine::adjacent_threads(16),
            Machine::adjacent_threads(4),
        ] {
            let files = machine.write();
            for workers in 1..machine.cpus.len() {
                let layout = |cpus: &CpuSet| {
                    let topology = files.sysfs().topology(cpus);
                    let claim = CpuClaim::among(topology, workers, &CLAIMED);
                    (claim.layout().clone(), claim.hot_cpus())
                };
                let (before, hot) = layout(&set(&machine.cpus));
                let left = hot.into_iter().chain(before.coordinator).collect();
                assert_eq!(layout(&left).0, before);
            }
        }
    }

    #[test]
    fn descriptions_for_people() {
        static CLAIMED: Mutex<Vec<CpuId>> = Mutex::new(Vec::new());
        let describe = |machine: Machine, workers| {
            CpuClaim::among(machine.topology(), workers, &CLAIMED).describe()
        };
        assert_eq!(
            describe(Machine::chiplets(), 8),
            "CPU layout: timer=0:workers=1-8:coordinator=9\n  \
             L3 cache of CPUs 0-3,32-35, node 0, socket 0: timer 0, workers 1-3\n  \
             L3 cache of CPUs 4-7,36-39, node 0, socket 0: workers 4-7\n  \
             L3 cache of CPUs 8-11,40-43, node 1, socket 0: workers 8, coordinator 9\n  \
             not used: 32, on the physical core of the timer"
        );
        assert_eq!(
            describe(Machine::adjacent_threads(4), 2),
            "CPU layout: timer=0:workers=2-3:coordinator=1\n  \
             L3 cache of CPUs 0-3, node 0, socket 0: timer 0, workers 2-3, coordinator 1\n  \
             the timer shares its physical core with the coordinator on 1\n  \
             2 of 2 workers share a physical core with another one"
        );
        assert_eq!(
            describe(Machine::adjacent_threads(4), 5),
            "CPU layout: timer=0:workers=2-3,1\n  \
             L3 cache of CPUs 0-3, node 0, socket 0: timer 0, workers 2-3,1\n  \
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
        static CLAIMED: Mutex<Vec<CpuId>> = Mutex::new(Vec::new());
        let layout: CoreLayout = "timer=0:workers=1-3:coordinator=4".parse().unwrap();
        assert!(layout.check_allowed(&set(&[0, 1, 2, 3, 4])).is_ok());
        let error = layout
            .check_allowed(&set(&[0, 1, 4, 5]))
            .unwrap_err()
            .to_string();
        assert!(error.contains("CPU 2-3 is not among"), "{error}");

        let two = layout.clone().for_workers(2).unwrap();
        assert_eq!(two.to_string(), "timer=0:workers=1-2:coordinator=4");
        let error = layout.clone().for_workers(4).unwrap_err().to_string();
        assert!(error.contains("for 3 workers, not for 4"), "{error}");

        let topology = Machine::monolithic().topology();
        let claim = |layout| CpuClaim::exactly(topology.clone(), layout, &CLAIMED);
        let first = claim(two).unwrap();
        assert_eq!(first.hot_cpus(), [0, 1, 2, 8].map(CpuId));
        let error = claim(layout.clone()).map(|_| ()).unwrap_err().to_string();
        assert!(error.contains("another test uses CPU 0,4,1-2"), "{error}");
        drop(first);
        assert!(claim(layout).is_ok());
    }

    #[test]
    fn tests_that_run_at_the_same_time_do_not_share_cpus() {
        static CLAIMED: Mutex<Vec<CpuId>> = Mutex::new(Vec::new());
        let topology = Machine::flat(5).topology();
        let claim = |workers| CpuClaim::among(topology.clone(), workers, &CLAIMED);
        let first = claim(1);
        assert_eq!(first.layout(), &CoreLayout::new(&[0, 1, 2].map(CpuId), 1));
        let second = claim(2);
        assert_eq!(second.layout(), &CoreLayout::new(&[3, 4].map(CpuId), 2));
        let third = claim(1);
        assert_eq!(third.layout(), &CoreLayout::new(&[].map(CpuId), 1));
        drop(third);
        drop(first);
        assert_eq!(
            claim(1).layout(),
            &CoreLayout::new(&[0, 1, 2].map(CpuId), 1)
        );
        drop(second);
        assert!(CLAIMED.lock().unwrap().is_empty());
    }

    #[test]
    fn tests_that_run_at_the_same_time_do_not_share_the_core_of_a_timer() {
        static CLAIMED: Mutex<Vec<CpuId>> = Mutex::new(Vec::new());
        let topology = Machine::monolithic().topology();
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
}
