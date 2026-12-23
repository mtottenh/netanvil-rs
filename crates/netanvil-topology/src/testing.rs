//! Machines that do not exist, for tests.
//!
//! ```
//! use netanvil_topology::testing::Machine;
//!
//! let topology = Machine::chiplets().topology();
//! assert_eq!(topology.domains().len(), 8);
//!
//! // Two sockets whose firmware does not mention the L3 caches.
//! let machine = Machine {
//!     l3: None,
//!     ..Machine::two_sockets()
//! };
//! assert_eq!(machine.topology().domains().len(), 2);
//! ```

use std::fs;

use crate::{format_cpu_list, CpuId, CpuSet, Sysfs, Topology};

/// A machine, described by functions of the numbers of its CPUs. They return
/// any number that is the same for CPUs that share something.
#[derive(Debug, Clone)]
pub struct Machine {
    /// Those that are online.
    pub cpus: Vec<usize>,
    pub core: fn(usize) -> usize,
    /// `None`: no information. The function returns `None` for a CPU without
    /// such a cache.
    pub l3: Option<fn(usize) -> Option<usize>>,
    /// `None`: a kernel without NUMA support.
    pub node: Option<fn(usize) -> usize>,
    /// `None`: the firmware does not tell.
    pub package: Option<fn(usize) -> usize>,
}

impl Machine {
    /// Two sockets with two memory nodes each, and two core complexes of 4 cores
    /// per node. CPUs 0-31 are the first threads of the cores, 32-63 the second.
    pub fn chiplets() -> Self {
        Self {
            cpus: (0..64).collect(),
            core: |cpu| cpu % 32,
            l3: Some(|cpu| Some(cpu % 32 / 4)),
            node: Some(|cpu| cpu % 32 / 8),
            package: Some(|cpu| cpu % 32 / 16),
        }
    }

    /// 8 cores with one L3 cache. CPUs n and n + 8 are one core.
    pub fn monolithic() -> Self {
        Self {
            cpus: (0..16).collect(),
            core: |cpu| cpu % 8,
            ..Self::flat(16)
        }
    }

    /// Two threads per core with adjacent numbers, and one L3 cache.
    pub fn adjacent_threads(cpus: usize) -> Self {
        Self {
            core: |cpu| cpu / 2,
            ..Self::flat(cpus)
        }
    }

    /// Two sockets with 8 cores each, without second threads.
    pub fn two_sockets() -> Self {
        Self {
            l3: Some(|cpu| Some(cpu / 8)),
            node: Some(|cpu| cpu / 8),
            package: Some(|cpu| cpu / 8),
            ..Self::flat(16)
        }
    }

    /// Everything is shared by all, and every CPU is a core: what many virtual
    /// machines look like.
    pub fn flat(cpus: usize) -> Self {
        Self {
            cpus: (0..cpus).collect(),
            core: |cpu| cpu,
            l3: Some(|_| Some(0)),
            node: Some(|_| 0),
            package: Some(|_| 0),
        }
    }

    /// The topology of all CPUs.
    pub fn topology(&self) -> Topology {
        self.topology_of(&self.cpus)
    }

    /// The topology of the CPUs that a process may use.
    pub fn topology_of(&self, usable: &[usize]) -> Topology {
        self.write().sysfs().topology(&set(usable))
    }

    /// The files in which Linux would describe this machine.
    pub fn write(&self) -> Files {
        let files = Files(tempfile::tempdir().expect("create a directory"));
        files.write("cpu/online", &self.list(|_| true));
        for &cpu in &self.cpus {
            let core = self.list(|other| (self.core)(other) == (self.core)(cpu));
            files.write(&format!("cpu/cpu{cpu}/topology/core_cpus_list"), &core);
            let package = self.package.map_or("-1".into(), |of| of(cpu).to_string());
            files.write(
                &format!("cpu/cpu{cpu}/topology/physical_package_id"),
                &package,
            );
            let Some(l3) = self.l3 else { continue };
            let mut caches = vec![(2, core)];
            if let Some(cache) = l3(cpu) {
                caches.push((3, self.list(|other| l3(other) == Some(cache))));
            }
            for (index, (level, cpus)) in caches.into_iter().enumerate() {
                let cache = format!("cpu/cpu{cpu}/cache/index{index}");
                files.write(&format!("{cache}/level"), &level.to_string());
                files.write(&format!("{cache}/shared_cpu_list"), &cpus);
            }
        }
        if let Some(node_of) = self.node {
            let last = self.cpus.iter().map(|&cpu| node_of(cpu)).max();
            for node in 0..=last.unwrap_or(0) {
                let cpus = self.list(|cpu| node_of(cpu) == node);
                files.write(&format!("node/node{node}/cpulist"), &cpus);
            }
            files.write("node/possible", "0-7");
        }
        files
    }

    fn list(&self, belongs: impl Fn(usize) -> bool) -> String {
        let cpus = self.cpus.iter().copied().filter(|&cpu| belongs(cpu));
        format_cpu_list(&cpus.map(CpuId).collect::<Vec<_>>())
    }
}

/// A set of the CPUs with these numbers.
pub fn set(cpus: &[usize]) -> CpuSet {
    cpus.iter().copied().map(CpuId).collect()
}

/// A directory like `/sys/devices/system` that is deleted when dropped.
pub struct Files(tempfile::TempDir);

impl Files {
    pub fn sysfs(&self) -> Sysfs {
        Sysfs::at(self.0.path())
    }

    /// Create or replace a file, for example `cpu/cpu3/topology/core_cpus_list`.
    pub fn write(&self, path: &str, text: &str) {
        let path = self.0.path().join(path);
        let dir = path.parent().expect("a file in the directory");
        fs::create_dir_all(dir).expect("create a directory");
        fs::write(path, format!("{text}\n")).expect("write a file");
    }

    pub fn remove(&self, path: &str) {
        fs::remove_file(self.0.path().join(path)).expect("remove a file");
    }
}
