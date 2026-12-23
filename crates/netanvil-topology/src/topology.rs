//! What CPUs share.

use std::collections::BTreeMap;

use crate::{CoreId, CpuId, CpuSet, NumaNodeId, PackageId, Sysfs};

/// Some CPUs of a machine, usually those that a process may use, and what they
/// share.
///
/// Other CPUs of the machine are not part of it, but can share a core or a cache
/// with those that are. For cores, [`Core::outside`] tells.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Topology {
    cpus: BTreeMap<CpuId, Cpu>,
    /// All threads of the cores that are known, whether part of this or not.
    threads: BTreeMap<CoreId, CpuSet>,
    problems: Vec<String>,
}

/// One CPU and where it is. `None` means that it is not known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cpu {
    pub id: CpuId,
    /// CPUs with the same one are hardware threads of one physical core. Known
    /// for all CPUs of a topology or for none.
    pub core: Option<CoreId>,
    pub l3: L3,
    pub node: Option<NumaNodeId>,
    pub package: Option<PackageId>,
}

/// The L3 cache of a CPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum L3 {
    Unknown,
    /// The caches are known, and there is none. Some small cores have no L3
    /// cache, others do not have it at all.
    Absent,
    /// Which one, by the first CPU that shares it, whether usable or not.
    SharedFrom(CpuId),
}

/// Cores for which the same is known about L3 cache, NUMA node and socket.
///
/// With [`L3::SharedFrom`], they share a cache, and are the best place for
/// threads that exchange a lot of data: a core complex on AMD EPYC, usually a
/// whole socket elsewhere. **Otherwise they do not**, or nobody knows: with
/// [`L3::Absent`] there is no such cache, and with [`L3::Unknown`] there can be
/// any number of them in one domain. All that these cores have in common then is
/// the node, or not even that if `node` is `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Domain {
    pub l3: L3,
    pub node: Option<NumaNodeId>,
    pub package: Option<PackageId>,
    /// In the order of their first CPUs.
    pub cores: Vec<Core>,
}

/// The CPUs of a physical core. If it is not known which belong together, every
/// CPU has its own `Core`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Core {
    pub id: Option<CoreId>,
    /// In ascending order. Not empty.
    pub cpus: Vec<CpuId>,
    /// Other threads of this core that are online, but not part of the
    /// topology: this process may not use them, but something else may run
    /// there and slow this core down. `None` if the cores are not known.
    pub outside: Option<CpuSet>,
}

impl Topology {
    /// The topology of this machine, limited to these CPUs. Those that are
    /// offline are left out.
    ///
    /// **A pinned thread gets a topology of one CPU** if it asks for its
    /// [`usable_cpus`](crate::usable_cpus). Ask before pinning, or name the CPUs.
    pub fn of_this_machine(cpus: &CpuSet) -> Self {
        Sysfs::default().topology(cpus)
    }

    pub(crate) fn new(
        cpus: Vec<Cpu>,
        threads: BTreeMap<CoreId, CpuSet>,
        problems: Vec<String>,
    ) -> Self {
        Self {
            threads,
            cpus: cpus.into_iter().map(|cpu| (cpu.id, cpu)).collect(),
            problems,
        }
    }

    /// In ascending order.
    pub fn cpus(&self) -> impl Iterator<Item = &Cpu> {
        self.cpus.values()
    }

    /// `None` if the CPU is not part of this topology.
    pub fn cpu(&self, id: CpuId) -> Option<&Cpu> {
        self.cpus.get(&id)
    }

    /// The CPUs of this topology on the physical core of this one, and itself.
    /// `None` if the cores are not known, or the CPU is not part of this.
    pub fn core_mates(&self, id: CpuId) -> Option<CpuSet> {
        let core = self.cpu(id)?.core?;
        let mates = self.cpus().filter(|cpu| cpu.core == Some(core));
        Some(mates.map(|cpu| cpu.id).collect())
    }

    /// All CPUs, grouped, in the order of the first CPUs.
    pub fn domains(&self) -> Vec<Domain> {
        let mut domains: Vec<Domain> = Vec::new();
        for cpu in self.cpus() {
            let place = |domain: &Domain| (domain.l3, domain.node, domain.package);
            let same = |domain: &&mut Domain| place(domain) == (cpu.l3, cpu.node, cpu.package);
            let domain = match domains.iter_mut().find(same) {
                Some(domain) => domain,
                None => {
                    domains.push(Domain {
                        l3: cpu.l3,
                        node: cpu.node,
                        package: cpu.package,
                        cores: Vec::new(),
                    });
                    domains.last_mut().expect("one was just added")
                }
            };
            let core = domain.cores.iter_mut();
            match core
                .rev()
                .find(|core| core.id.is_some() && core.id == cpu.core)
            {
                Some(core) => core.cpus.push(cpu.id),
                None => domain.cores.push(Core {
                    id: cpu.core,
                    cpus: vec![cpu.id],
                    outside: cpu.core.map(|core| self.outside(core)),
                }),
            }
        }
        domains
    }

    fn outside(&self, core: CoreId) -> CpuSet {
        let threads = self.threads.get(&core).into_iter().flat_map(CpuSet::iter);
        threads.filter(|&cpu| self.cpu(cpu).is_none()).collect()
    }

    /// Why something is unknown, for people. Not everything that is unknown is
    /// a problem: a kernel without NUMA support has no nodes, for example.
    pub fn problems(&self) -> &[String] {
        &self.problems
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{set, Machine};

    /// The CPUs of each core of each domain.
    fn groups(topology: &Topology) -> Vec<Vec<Vec<usize>>> {
        let numbers = |core: &Core| core.cpus.iter().map(|cpu| cpu.0).collect();
        let domains = topology.domains();
        let cores = |domain: &Domain| domain.cores.iter().map(numbers).collect();
        domains.iter().map(cores).collect()
    }

    #[test]
    fn domains_are_cores_that_share_l3_and_node() {
        let topology = Machine::chiplets().topology();
        assert_eq!(topology.problems(), [""; 0]);
        let domains = topology.domains();
        assert_eq!(domains.len(), 8);
        assert_eq!(groups(&topology)[2], [[8, 40], [9, 41], [10, 42], [11, 43]]);
        assert_eq!(domains[2].l3, L3::SharedFrom(CpuId(8)));
        assert_eq!(domains[2].node, Some(NumaNodeId(1)));
        assert_eq!(domains[2].package, Some(PackageId(0)));
        assert_eq!(domains[7].package, Some(PackageId(1)));

        let cpu = topology.cpu(CpuId(63)).unwrap();
        assert_eq!(cpu.core, Some(CoreId(CpuId(31))));
        assert_eq!(cpu.node, Some(NumaNodeId(3)));
        assert_eq!(topology.cpu(CpuId(64)), None);
        assert_eq!(topology.core_mates(CpuId(63)), Some(set(&[31, 63])));
        assert_eq!(topology.core_mates(CpuId(64)), None);

        // All of a socket share an L3 cache, but the BIOS presents two nodes.
        let machine = Machine {
            node: Some(|cpu| cpu % 8 / 4),
            ..Machine::monolithic()
        };
        assert_eq!(machine.topology().domains().len(), 2);
    }

    #[test]
    fn a_restricted_process_sees_parts_of_cores_and_domains() {
        let topology = Machine::chiplets().topology_of(&[3, 13, 35, 14, 62]);
        assert_eq!(
            groups(&topology),
            [vec![vec![3, 35]], vec![vec![13], vec![14]], vec![vec![62]]]
        );
        // CPUs that it may not use are not mates, but they are there.
        let outside: Vec<_> = topology
            .domains()
            .iter()
            .flat_map(|domain| &domain.cores)
            .map(|core| core.outside.as_ref().unwrap().to_string())
            .collect();
        assert_eq!(outside, ["", "45", "46", "30"]);
        assert_eq!(topology.core_mates(CpuId(62)), Some(set(&[62])));
        // Names can be those of such CPUs.
        let last = topology.cpu(CpuId(62)).unwrap();
        assert_eq!(last.core, Some(CoreId(CpuId(30))));
        assert_eq!(last.l3, L3::SharedFrom(CpuId(28)));
    }

    #[test]
    fn numbers_with_gaps_and_beyond_1024() {
        let machine = Machine {
            cpus: (0..1280).chain(2000..2008).collect(),
            core: |cpu| cpu % 640,
            l3: Some(|cpu| Some(cpu % 640 / 8)),
            ..Machine::flat(0)
        };
        let topology = machine.topology();
        assert_eq!(topology.cpus().count(), 1288);
        assert_eq!(topology.domains().len(), 80);
        assert_eq!(
            topology.core_mates(CpuId(2000)),
            Some(set(&[80, 720, 2000]))
        );
    }

    #[test]
    fn offline_cpus_are_left_out() {
        let machine = Machine {
            cpus: vec![0, 1, 2, 4, 5, 8, 9, 10, 12],
            ..Machine::monolithic()
        };
        // The caller still believes in all 16.
        let topology = machine.topology_of(&(0..16).collect::<Vec<_>>());
        assert_eq!(
            groups(&topology),
            [[vec![0, 8], vec![1, 9], vec![2, 10], vec![4, 12], vec![5]]]
        );
        // Nothing can run on CPU 13.
        assert_eq!(topology.domains()[0].cores[4].outside, Some(set(&[])));
        assert_eq!(topology.problems(), [""; 0]);
    }

    #[test]
    fn unknown_is_not_absent() {
        let l3_of_last = |machine: Machine| {
            let topology = machine.topology();
            assert_eq!(topology.problems(), [""; 0]);
            let l3 = topology.cpus().last().unwrap().l3;
            (l3, groups(&topology).len())
        };
        let unknown = Machine {
            l3: None,
            ..Machine::two_sockets()
        };
        // Two nodes are left.
        assert_eq!(l3_of_last(unknown), (L3::Unknown, 2));
        let absent = Machine {
            l3: Some(|_| None),
            ..Machine::two_sockets()
        };
        assert_eq!(l3_of_last(absent), (L3::Absent, 2));
        // Like the smallest cores of a laptop.
        let some = Machine {
            l3: Some(|cpu| (cpu < 6).then_some(0)),
            ..Machine::flat(8)
        };
        assert_eq!(l3_of_last(some), (L3::Absent, 2));

        let silent = Machine {
            node: None,
            package: None,
            ..Machine::two_sockets()
        };
        let topology = silent.topology();
        assert_eq!(topology.problems(), [""; 0]);
        let cpu = topology.cpu(CpuId(9)).unwrap();
        assert_eq!((cpu.node, cpu.package), (None, None));
        assert_eq!(topology.domains().len(), 2);
    }

    #[test]
    fn files_of_older_kernels() {
        let files = Machine::monolithic().write();
        files.remove("cpu/online");
        for cpu in 0..16 {
            files.remove(&format!("cpu/cpu{cpu}/topology/core_cpus_list"));
            let threads = format!("{},{}", cpu % 8, cpu % 8 + 8);
            files.write(
                &format!("cpu/cpu{cpu}/topology/thread_siblings_list"),
                &threads,
            );
        }
        let topology = files.sysfs().topology(&set(&[1, 9]));
        assert_eq!(topology, Machine::monolithic().topology_of(&[1, 9]));

        // Some versions end lists with a NUL.
        let files = Machine::monolithic().write();
        for (file, list) in [
            ("cpu/online", "0-15"),
            ("cpu/cpu1/topology/core_cpus_list", "1,9"),
            ("cpu/cpu1/cache/index1/shared_cpu_list", "0-15"),
            ("node/node0/cpulist", "0-15"),
        ] {
            files.write(file, &format!("{list}\n\0"));
        }
        let topology = files.sysfs().topology(&set(&[1, 9]));
        assert_eq!(topology, Machine::monolithic().topology_of(&[1, 9]));
    }

    /// Only what is wrong is unknown, but for all CPUs.
    #[test]
    fn unreadable_and_contradictory_information() {
        let with = |file: &str, text: Option<&str>, expected: &str| {
            let files = Machine::monolithic().write();
            match text {
                Some(text) => files.write(file, text),
                None => files.remove(file),
            }
            let topology = files.sysfs().topology(&set(&[0, 1, 2, 8, 9, 10]));
            let problems = topology.problems();
            assert_eq!(problems.len(), 1, "{file}: {problems:?}");
            assert!(problems[0].contains(expected), "{file}: {problems:?}");
            assert_eq!(topology.cpus().count(), 6);
            topology
        };
        let threads = "cpu/cpu9/topology/core_cpus_list";
        for (text, expected) in [
            (None, "threads of its core for CPU 9"),
            (Some("?"), "'?' is not the number"),
            (Some("8"), "CPU 9 is missing"),
            (Some("1,8-9"), "contradict"),
            (Some("0,9"), "contradict"),
        ] {
            let topology = with(threads, text, expected);
            assert!(topology.cpus().all(|cpu| cpu.core.is_none()));
            assert_eq!(groups(&topology)[0].len(), 6);
            assert_eq!(topology.core_mates(CpuId(1)), None);
            assert_eq!(topology.domains()[0].cores[0].outside, None);
            assert!(topology.cpus().all(|cpu| cpu.node.is_some()));
        }
        let l3 = "cpu/cpu9/cache/index1/shared_cpu_list";
        for text in [Some("8-9"), None] {
            let topology = with(l3, text, "CPU 9 differs");
            assert!(topology.cpus().all(|cpu| cpu.l3 == L3::Unknown));
            assert!(topology.cpus().all(|cpu| cpu.core.is_some()));
        }
        let topology = with(
            "node/node1/cpulist",
            Some("9"),
            "CPU 9 is in memory nodes 0 and 1",
        );
        assert!(topology.cpus().all(|cpu| cpu.node.is_none()));
        // A node that is offline takes nothing from the others.
        let topology = with("node/node0/cpulist", Some("0-1,3-9,11-15"), "has CPUs 2,10");
        let without: CpuSet = topology
            .cpus()
            .filter(|cpu| cpu.node.is_none())
            .map(|cpu| cpu.id)
            .collect();
        assert_eq!(without, set(&[2, 10]));
        let package = "cpu/cpu9/topology/physical_package_id";
        let topology = with(package, Some("x"), "physical_package_id");
        assert!(topology.cpus().all(|cpu| cpu.package.is_none()));
        with("cpu/online", Some("11-15"), "only CPUs 11-15 are online");
        with("cpu/online", Some("x"), "which CPUs are online");
    }

    #[test]
    fn without_any_files_only_the_cpus_are_known() {
        let nothing = Sysfs::at("/nonexistent").topology(&set(&[3, 5]));
        assert_eq!(groups(&nothing), [[[3], [5]]]);
        assert_eq!(nothing.core_mates(CpuId(3)), None);
        assert_eq!(nothing.domains()[0].l3, L3::Unknown);
        assert_eq!(nothing.problems().len(), 1);
    }

    #[test]
    fn this_machine_has_the_cpus_that_we_may_use() {
        let usable = crate::usable_cpus();
        let topology = Topology::of_this_machine(&usable);
        assert_eq!(
            topology.cpus().map(|cpu| cpu.id).collect::<CpuSet>(),
            usable
        );
    }
}
