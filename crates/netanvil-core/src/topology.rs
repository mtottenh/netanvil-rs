//! Which CPUs share a physical core, an L3 cache, a memory node or a socket.
//!
//! Read from sysfs, which describes the whole machine even inside a container.
//! What a process may use is a different question, so [`Topology::read`] takes
//! those CPUs as an argument and leaves out all others.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// Where Linux describes the hardware.
const SYSFS: &str = "/sys/devices/system";

/// No machine has a CPU with this number. Limits what a list like `0-4294967295`
/// can do.
const MAX_CPU: usize = 1 << 20;

/// The usable CPUs of a machine, by what they share.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Topology {
    /// In the order of their first CPUs.
    pub domains: Vec<Domain>,
    /// Why this is not the real topology, but one core per CPU in a single
    /// domain.
    pub unknown_because: Option<String>,
}

/// Cores that share an L3 cache and a memory node. Threads that exchange data
/// all the time are best kept in one.
///
/// A core complex on AMD EPYC, usually a whole socket elsewhere. Without
/// information about the L3 cache, all cores of a memory node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Domain {
    pub has_l3: bool,
    pub node: usize,
    pub package: Option<usize>,
    /// The usable CPUs of each physical core, in the order of the first ones.
    pub cores: Vec<Vec<usize>>,
}

impl Topology {
    /// The topology of this machine. If it cannot be determined, every CPU
    /// counts as a core, see [`unknown_because`](Self::unknown_because).
    pub fn of_this_machine(cpus: &[usize]) -> Self {
        Self::read(Path::new(SYSFS), cpus).unwrap_or_else(|reason| Self {
            unknown_because: Some(reason),
            ..Self::flat(cpus)
        })
    }

    /// Every CPU is a core of its own, and all are equally close.
    pub(crate) fn flat(cpus: &[usize]) -> Self {
        Self {
            domains: vec![Domain {
                has_l3: false,
                node: 0,
                package: None,
                cores: cpus.iter().map(|&cpu| vec![cpu]).collect(),
            }],
            unknown_because: None,
        }
    }

    /// Read what a directory like `/sys/devices/system` says about these CPUs.
    /// Those that are offline are left out.
    ///
    /// The threads of a core have to be known. An L3 cache does not: small
    /// cores of some machines have none, and firmware does not always mention
    /// it. Kernels without NUMA support have no list of nodes.
    pub fn read(sysfs: &Path, cpus: &[usize]) -> Result<Self, String> {
        let mut cpus = cpus.to_vec();
        if let Some(online) = read_list_if_exists(&sysfs.join("cpu/online"))? {
            cpus.retain(|cpu| online.binary_search(cpu).is_ok());
        }
        if cpus.is_empty() {
            return Err("none of the CPUs is online".into());
        }
        let nodes = read_nodes(&sysfs.join("node"))?;

        // First CPU of the physical core => what its threads have in common, and
        // those that are usable.
        let mut cores: BTreeMap<usize, (Vec<usize>, Location, Vec<usize>)> = BTreeMap::new();
        for cpu in cpus {
            let dir = sysfs.join(format!("cpu/cpu{cpu}"));
            let threads = read_threads(&dir, cpu)?;
            let location = Location {
                l3: read_l3(&dir, cpu)?,
                node: match &nodes {
                    Some(nodes) => *nodes
                        .get(&cpu)
                        .ok_or_else(|| format!("CPU {cpu} is not in any memory node"))?,
                    None => 0,
                },
                package: read_package(&dir)?,
            };
            let (known_threads, known_location, usable) = cores
                .entry(threads[0])
                .or_insert_with(|| (threads.clone(), location, Vec::new()));
            if (&*known_threads, &*known_location) != (&threads, &location) {
                return Err(format!("contradictory information about CPU {cpu}"));
            }
            usable.push(cpu);
        }

        let mut domains: BTreeMap<Location, Domain> = BTreeMap::new();
        for (_, location, core) in cores.into_values() {
            let domain = domains.entry(location).or_insert_with(|| Domain {
                has_l3: location.l3.is_some(),
                node: location.node,
                package: location.package,
                cores: Vec::new(),
            });
            domain.cores.push(core);
        }
        let mut domains: Vec<_> = domains.into_values().collect();
        for domain in &mut domains {
            domain.cores.sort_unstable();
        }
        domains.sort_by_key(|domain| domain.cores[0][0]);
        Ok(Self {
            domains,
            unknown_because: None,
        })
    }

    /// All usable CPUs that share a physical core with this one, and itself.
    pub fn core_of(&self, cpu: usize) -> &[usize] {
        let mut cores = self.domains.iter().flat_map(|domain| &domain.cores);
        cores
            .find(|core| core.contains(&cpu))
            .map_or(&[], |core| core.as_slice())
    }

    /// The CPUs that are not taken, in the order in which the threads of a test
    /// should get them.
    ///
    /// The first is for the timer: on a core that nobody uses, in the domain
    /// that has most of them. Then come the other cores, the closest ones
    /// first. Their second threads follow only after that: a CPU that shares its
    /// core with a busy one is worth much less than a core far away. The other
    /// threads of the timer's own core come last.
    pub(crate) fn by_preference(&self, taken: &[usize]) -> Vec<usize> {
        let is_free = |cpu: &usize| !taken.contains(cpu);
        let unused_cores = |domain: &Domain| {
            let unused = domain.cores.iter().filter(|core| core.iter().all(is_free));
            unused.count()
        };
        let timer = self
            .domains
            .iter()
            .flat_map(|domain| domain.cores.iter().map(move |core| (domain, core)))
            .filter(|(_, core)| core.iter().any(is_free))
            // The first of the best ones.
            .min_by_key(|(domain, core)| {
                let is_shared = !core.iter().all(is_free);
                (is_shared, std::cmp::Reverse(unused_cores(domain)))
            });
        let Some((home, timer_core)) = timer else {
            return Vec::new();
        };

        let mut others = Vec::new();
        for (index, domain) in self.domains.iter().enumerate() {
            let distance = match domain {
                _ if std::ptr::eq(domain, home) => 0,
                _ if domain.package != home.package => 3,
                _ if domain.node != home.node => 2,
                _ => 1,
            };
            for core in &domain.cores {
                let busy = core.iter().filter(|cpu| !is_free(cpu)).count();
                for (n, &cpu) in core.iter().filter(|cpu| is_free(cpu)).enumerate() {
                    let with_timer = core == timer_core;
                    others.push(((with_timer, busy + n, distance, index, cpu), cpu));
                }
            }
        }
        others.sort_unstable();
        let mut cpus: Vec<_> = others.into_iter().map(|(_, cpu)| cpu).collect();
        // The timer has the first of its core, which is the best one in there.
        if let Some(position) = cpus.iter().position(|cpu| timer_core.contains(cpu)) {
            cpus[..=position].rotate_right(1);
        }
        cpus
    }
}

/// What the threads of a core have in common.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Location {
    /// First CPU that uses the cache, whether usable or not.
    l3: Option<usize>,
    node: usize,
    package: Option<usize>,
}

/// The threads of the physical core of this CPU.
fn read_threads(dir: &Path, cpu: usize) -> Result<Vec<usize>, String> {
    // The second name is that of kernels before 5.3.
    for name in ["topology/core_cpus_list", "topology/thread_siblings_list"] {
        if let Some(threads) = read_list_with(&dir.join(name), cpu)? {
            return Ok(threads);
        }
    }
    Err(format!("no list of the threads of a core for CPU {cpu}"))
}

/// The first CPU that shares the L3 cache of this one.
fn read_l3(dir: &Path, cpu: usize) -> Result<Option<usize>, String> {
    for index in 0.. {
        let cache = dir.join(format!("cache/index{index}"));
        match read_if_exists(&cache.join("level"))?.as_deref() {
            Some("3") => {
                let cpus = read_list_with(&cache.join("shared_cpu_list"), cpu)?;
                return Ok(cpus.map(|cpus| cpus[0]));
            }
            Some(_) => {}
            None => break,
        }
    }
    Ok(None)
}

fn read_package(dir: &Path) -> Result<Option<usize>, String> {
    let path = dir.join("topology/physical_package_id");
    match read_if_exists(&path)?.as_deref() {
        // Some firmware does not tell.
        None | Some("-1") => Ok(None),
        Some(id) => {
            let id = id.parse();
            id.map(Some).map_err(|e| format!("{}: {e}", path.display()))
        }
    }
}

/// The memory node of each CPU. `None` if the kernel does not know about nodes.
fn read_nodes(dir: &Path) -> Result<Option<BTreeMap<usize, usize>>, String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(None);
    };
    let mut nodes = BTreeMap::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let node = name.to_str().and_then(|name| name.strip_prefix("node"));
        let Some(node) = node.and_then(|node| node.parse().ok()) else {
            continue;
        };
        // Nodes that only have memory have an empty list.
        let cpus = read_list_if_exists(&entry.path().join("cpulist"))?;
        nodes.extend(cpus.unwrap_or_default().into_iter().map(|cpu| (cpu, node)));
    }
    Ok(Some(nodes))
}

fn read_if_exists(path: &Path) -> Result<Option<String>, String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text.trim().to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

/// In ascending order.
fn read_list_if_exists(path: &Path) -> Result<Option<Vec<usize>>, String> {
    let Some(text) = read_if_exists(path)? else {
        return Ok(None);
    };
    let mut cpus = parse_cpu_list(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    cpus.sort_unstable();
    Ok(Some(cpus))
}

/// A list that must contain this CPU.
fn read_list_with(path: &Path, cpu: usize) -> Result<Option<Vec<usize>>, String> {
    let cpus = read_list_if_exists(path)?;
    if cpus.as_ref().is_some_and(|cpus| !cpus.contains(&cpu)) {
        return Err(format!("CPU {cpu} is missing in {}", path.display()));
    }
    Ok(cpus)
}

/// Parse a list like `0-3,8`, as used by the kernel and `taskset`. Keeps the
/// order.
pub fn parse_cpu_list(text: &str) -> Result<Vec<usize>, String> {
    let parse = |number: &str| match number.trim().parse::<usize>() {
        Ok(cpu) if cpu < MAX_CPU => Ok(cpu),
        _ => Err(format!("'{number}' is not the number of a CPU")),
    };
    let mut cpus = Vec::new();
    if text.trim().is_empty() {
        return Ok(cpus);
    }
    for part in text.split(',') {
        let (first, last) = match part.split_once('-') {
            Some((first, last)) => (parse(first)?, parse(last)?),
            None => (parse(part)?, parse(part)?),
        };
        if first > last {
            return Err(format!("'{part}' is not a range of CPUs"));
        }
        cpus.extend(first..=last);
    }
    Ok(cpus)
}

/// The opposite of [`parse_cpu_list`].
pub fn format_cpu_list(cpus: &[usize]) -> String {
    let runs = cpus.chunk_by(|a, b| a + 1 == *b);
    let runs = runs.map(|run| match run {
        [cpu] => cpu.to_string(),
        _ => format!("{}-{}", run[0], run[run.len() - 1]),
    });
    runs.collect::<Vec<_>>().join(",")
}

#[cfg(test)]
pub(crate) mod fixtures {
    //! Directories like `/sys/devices/system` of machines we do not have.

    use super::*;

    /// A machine whose CPUs are described by functions of their numbers.
    pub(crate) struct Machine {
        pub cpus: Vec<usize>,
        /// Any number that is the same for the threads of a core, and so on.
        pub core: fn(usize) -> usize,
        pub l3: fn(usize) -> Option<usize>,
        pub node: fn(usize) -> usize,
        pub package: fn(usize) -> usize,
    }

    impl Machine {
        pub fn write(&self) -> tempfile::TempDir {
            let dir = tempfile::tempdir().unwrap();
            let write = |path: String, text: String| {
                let path = dir.path().join(path);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, text + "\n").unwrap();
            };
            write("cpu/online".into(), format_cpu_list(&self.cpus));
            for &cpu in &self.cpus {
                let core = self.list(|other| (self.core)(other) == (self.core)(cpu));
                write(
                    format!("cpu/cpu{cpu}/topology/core_cpus_list"),
                    core.clone(),
                );
                write(
                    format!("cpu/cpu{cpu}/topology/physical_package_id"),
                    (self.package)(cpu).to_string(),
                );
                let mut caches = vec![(2, core)];
                if let Some(l3) = (self.l3)(cpu) {
                    caches.push((3, self.list(|other| (self.l3)(other) == Some(l3))));
                }
                for (index, (level, cpus)) in caches.into_iter().enumerate() {
                    let cache = format!("cpu/cpu{cpu}/cache/index{index}");
                    write(format!("{cache}/level"), level.to_string());
                    write(format!("{cache}/shared_cpu_list"), cpus);
                }
            }
            let last_node = self.cpus.iter().map(|&cpu| (self.node)(cpu)).max();
            for node in 0..=last_node.unwrap() {
                let cpus = self.list(|cpu| (self.node)(cpu) == node);
                write(format!("node/node{node}/cpulist"), cpus);
            }
            write("node/possible".into(), "0-7".into());
            dir
        }

        fn list(&self, belongs: impl Fn(usize) -> bool) -> String {
            let cpus = self.cpus.iter().copied().filter(|&cpu| belongs(cpu));
            format_cpu_list(&cpus.collect::<Vec<_>>())
        }

        pub fn topology(&self) -> Topology {
            self.topology_of(&self.cpus)
        }

        pub fn topology_of(&self, usable: &[usize]) -> Topology {
            Topology::read(self.write().path(), usable).unwrap()
        }
    }

    /// Two sockets with two memory nodes each, two complexes of 4 cores per
    /// node. CPUs 0-31 are the first threads of the cores, 32-63 the second.
    pub(crate) fn chiplets() -> Machine {
        Machine {
            cpus: (0..64).collect(),
            core: |cpu| cpu % 32,
            l3: |cpu| Some(cpu % 32 / 4),
            node: |cpu| cpu % 32 / 8,
            package: |cpu| cpu % 32 / 16,
        }
    }

    /// 8 cores with one L3 cache. CPU n and n + 8 are one core.
    pub(crate) fn monolithic() -> Machine {
        Machine {
            cpus: (0..16).collect(),
            core: |cpu| cpu % 8,
            l3: |_| Some(0),
            node: |_| 0,
            package: |_| 0,
        }
    }

    /// `monolithic` with threads of a core next to each other: 0 and 1, ...
    pub(crate) fn adjacent() -> Machine {
        Machine {
            core: |cpu| cpu / 2,
            ..monolithic()
        }
    }

    /// Two such sockets, without second threads.
    pub(crate) fn two_sockets() -> Machine {
        Machine {
            cpus: (0..16).collect(),
            core: |cpu| cpu,
            l3: |cpu| Some(cpu / 8),
            node: |cpu| cpu / 8,
            package: |cpu| cpu / 8,
        }
    }

    /// A virtual machine that says nothing about its host.
    pub(crate) fn virtual_machine(cpus: usize) -> Machine {
        Machine {
            cpus: (0..cpus).collect(),
            core: |cpu| cpu,
            l3: |_| Some(0),
            node: |_| 0,
            package: |_| 0,
        }
    }

    /// A small machine with two threads per core, next to each other.
    pub(crate) fn small(cpus: usize) -> Machine {
        Machine {
            cpus: (0..cpus).collect(),
            ..adjacent()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    fn list(text: &str) -> Vec<usize> {
        parse_cpu_list(text).unwrap()
    }

    fn preference(topology: &Topology) -> String {
        format_cpu_list(&topology.by_preference(&[]))
    }

    #[test]
    fn lists_of_cpus() {
        assert_eq!(list("0-3,8,6-7\n"), [0, 1, 2, 3, 8, 6, 7]);
        assert_eq!(list("5"), [5]);
        assert_eq!(list("\n"), [0; 0]);
        for text in ["0-3,8,6-7", "1500", ""] {
            assert_eq!(format_cpu_list(&list(text)), text);
        }
        for text in ["a", "3-1", "1,,2", "-1", "0-", "0-4294967295", "0-3:1/2"] {
            assert!(parse_cpu_list(text).is_err(), "{text}");
        }
    }

    #[test]
    fn domains_are_cores_that_share_l3_and_node() {
        let topology = chiplets().topology();
        assert_eq!(topology.domains.len(), 8);
        assert_eq!(topology.unknown_because, None);
        let third = &topology.domains[2];
        assert_eq!(third.cores, [[8, 40], [9, 41], [10, 42], [11, 43]]);
        assert_eq!((third.node, third.package), (1, Some(0)));
        assert_eq!(topology.domains[7].package, Some(1));

        // All of a socket share an L3 cache, but the BIOS presents two nodes.
        let machine = Machine {
            node: |cpu| cpu % 8 / 4,
            ..monolithic()
        };
        assert_eq!(machine.topology().domains.len(), 2);
    }

    #[test]
    fn preference_with_chiplets() {
        // Complex, node, socket, the other socket; then the second threads.
        assert_eq!(preference(&chiplets().topology()), "0-31,33-63,32",);
        // From a complex in the middle.
        let usable = list("0-2,4-6,8-11,12-14,16-18");
        assert_eq!(
            preference(&chiplets().topology_of(&usable)),
            "8-14,0-2,4-6,16-18"
        );
    }

    #[test]
    fn preference_on_one_chip() {
        assert_eq!(preference(&monolithic().topology()), "0-7,9-15,8");
        assert_eq!(
            preference(&adjacent().topology()),
            "0,2,4,6,8,10,12,14,3,5,7,9,11,13,15,1"
        );
    }

    #[test]
    fn preference_with_two_sockets() {
        assert_eq!(preference(&two_sockets().topology()), "0-15");
        let usable = list("5-15");
        assert_eq!(preference(&two_sockets().topology_of(&usable)), "8-15,5-7");
    }

    #[test]
    fn a_flat_virtual_machine_keeps_the_numeric_order() {
        for n in 1..=8 {
            let topology = virtual_machine(n).topology();
            let expected: Vec<_> = (0..n).collect();
            assert_eq!(topology.by_preference(&[]), expected);
        }
    }

    #[test]
    fn a_restricted_cpuset_can_split_cores_and_domains() {
        let topology = chiplets().topology_of(&[3, 13, 35, 14, 62]);
        let cores: Vec<_> = topology.domains.iter().map(|d| &d.cores).collect();
        assert_eq!(
            cores,
            [
                &vec![vec![3, 35]],
                &vec![vec![13], vec![14]],
                &vec![vec![62]]
            ]
        );
        assert_eq!(topology.by_preference(&[]), [13, 14, 3, 62, 35]);
    }

    #[test]
    fn numbers_with_gaps_and_beyond_1024() {
        let machine = Machine {
            cpus: (0..1280).chain(2000..2008).collect(),
            core: |cpu| cpu % 640,
            l3: |cpu| Some(cpu % 640 / 8),
            node: |_| 0,
            package: |_| 0,
        };
        let topology = machine.topology();
        assert_eq!(topology.domains.len(), 80);
        let cpus = topology.by_preference(&[]);
        assert_eq!(cpus.len(), 1288);
        assert_eq!(cpus[..640], (0..640).collect::<Vec<_>>());
        assert_eq!(topology.core_of(1279), [639, 1279]);
        assert_eq!(topology.core_of(2000), [80, 720, 2000]);
    }

    #[test]
    fn offline_cpus_are_left_out() {
        let machine = Machine {
            cpus: vec![0, 1, 2, 4, 5, 8, 9, 10, 12],
            ..monolithic()
        };
        // The caller still believes in all 16.
        let topology = machine.topology_of(&(0..16).collect::<Vec<_>>());
        let cores = &topology.domains[0].cores;
        assert_eq!(
            cores[..],
            [vec![0, 8], vec![1, 9], vec![2, 10], vec![4, 12], vec![5]]
        );
    }

    #[test]
    fn cores_without_l3_are_grouped_by_node() {
        let machine = Machine {
            l3: |_| None,
            ..two_sockets()
        };
        let topology = machine.topology();
        assert_eq!(topology.domains.len(), 2);
        assert!(topology.domains.iter().all(|domain| !domain.has_l3));

        // Only some have none, like the smallest cores of a laptop.
        let machine = Machine {
            l3: |cpu| (cpu < 6).then_some(0),
            ..virtual_machine(8)
        };
        let topology = machine.topology();
        let sizes: Vec<_> = topology.domains.iter().map(|d| d.cores.len()).collect();
        assert_eq!(sizes, [6, 2]);
    }

    #[test]
    fn optional_files() {
        let dir = two_sockets().write();
        fs::remove_dir_all(dir.path().join("node")).unwrap();
        fs::remove_file(dir.path().join("cpu/online")).unwrap();
        for cpu in 0..16 {
            let cpu = dir.path().join(format!("cpu/cpu{cpu}/topology"));
            fs::write(cpu.join("physical_package_id"), "-1\n").unwrap();
            // As older kernels call it.
            fs::rename(cpu.join("core_cpus_list"), cpu.join("thread_siblings_list")).unwrap();
        }
        let cpus: Vec<_> = (0..16).collect();
        let topology = Topology::read(dir.path(), &cpus).unwrap();
        assert_eq!(topology.domains.len(), 2);
        assert_eq!(topology.domains[1].package, None);
    }

    #[test]
    fn missing_and_contradictory_information() {
        let refused = |file: &str, text: Option<&str>, expected: &str| {
            let dir = monolithic().write();
            let path = dir.path().join(file);
            match text {
                Some(text) => fs::write(path, text).unwrap(),
                None => fs::remove_file(path).unwrap(),
            }
            let error = Topology::read(dir.path(), &[0, 1, 2, 8, 9, 10]).unwrap_err();
            assert!(error.contains(expected), "{file}: {error}");
        };
        let threads = "cpu/cpu9/topology/core_cpus_list";
        refused(threads, None, "threads of a core for CPU 9");
        refused(threads, Some("?"), "'?' is not the number");
        refused(threads, Some("8"), "CPU 9 is missing");
        refused(threads, Some("1,8-9"), "contradictory");
        refused(threads, Some("0,9"), "contradictory");
        let l3 = "cpu/cpu9/cache/index1/shared_cpu_list";
        refused(l3, Some("8-9"), "contradictory");
        refused(l3, None, "contradictory");
        refused("node/node0/cpulist", Some("0-8"), "CPU 9 is not in any");
        refused("cpu/online", Some("11-15"), "online");

        let nothing = tempfile::tempdir().unwrap();
        assert!(Topology::read(nothing.path(), &[0]).is_err());
    }

    #[test]
    fn cores_that_are_in_use_come_later() {
        let topology = chiplets().topology();
        // A test with 5 workers, whose timer keeps CPU 32 free.
        let taken = list("0-6,32");
        let cpus = topology.by_preference(&taken);
        // A complex of its own, the rest of that node, the other node.
        assert_eq!(format_cpu_list(&cpus[..9]), "8-15,7");
        // The threads that share a core with the other test are last but the
        // one that shares it with the timer.
        assert_eq!(cpus.last(), Some(&40));
        assert_eq!(cpus.len(), 64 - 8);

        assert_eq!(topology.by_preference(&(0..64).collect::<Vec<_>>()), [0; 0]);
        // Nothing but second threads.
        let cpus = topology.by_preference(&list("0-31"));
        assert_eq!(format_cpu_list(&cpus), "32-63");
    }
}
