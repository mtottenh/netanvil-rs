//! Machines to test with.
//!
//! ```
//! use netanvil_topology::testing::Machine;
//!
//! let topology = Machine::epyc_7451().topology();
//! assert_eq!(topology.last_level_caches().len(), 16);
//! assert_eq!(topology.numa_domains().len(), 8);
//!
//! // The same with firmware that does not mention the caches.
//! let machine = Machine {
//!     last_level_cache: None,
//!     ..Machine::epyc_7451()
//! };
//! assert!(machine.topology().last_level_caches().is_empty());
//! ```

use std::fs;
use std::path::Path;

use crate::{sysfs, CpuId, CpuSet, Topology};

/// A machine, described by functions of the numbers of its CPUs. Where one says
/// what a CPU belongs to, it returns any number that is the same for all that
/// belong together. Where there is no function, the machine does not tell.
#[derive(Debug, Clone)]
pub struct Machine {
    /// Those that are online.
    pub cpus: Vec<usize>,
    pub core: fn(usize) -> usize,
    /// Its level, and which one it is.
    pub last_level_cache: Option<fn(usize) -> (u8, usize)>,
    /// Numbered from 0.
    pub numa_domain: Option<fn(usize) -> usize>,
    /// From one domain to another.
    pub numa_distance: Option<fn(usize, usize) -> u32>,
    pub package: Option<fn(usize) -> usize>,
    pub capacity: Option<fn(usize) -> u32>,
    pub max_mhz: Option<fn(usize) -> u32>,
    /// The name of the list for hybrid processors from Intel that has this CPU.
    /// Can be `None` for some CPUs.
    pub hybrid_list: Option<fn(usize) -> Option<&'static str>>,
}

/// Recorded from real machines, without what does not matter here. The recordings
/// are part of the tests of hwloc and util-linux.
impl Machine {
    /// Two sockets with 24 cores each. A socket has 8 L3 caches and 4 NUMA
    /// domains. CPUs n and n + 48 are siblings.
    pub fn epyc_7451() -> Self {
        Self {
            cpus: (0..96).collect(),
            core: |cpu| cpu % 48,
            last_level_cache: Some(|cpu| (3, cpu % 48 / 3)),
            numa_domain: Some(|cpu| cpu % 48 / 6),
            package: Some(|cpu| cpu % 48 / 24),
            max_mhz: Some(|_| 2300),
            ..Self::silent()
        }
    }

    /// Two sockets with 20 cores each, one L3 cache per socket, and sub-NUMA
    /// clustering: two NUMA domains share a cache. CPUs with even numbers are on
    /// one socket, and n and n + 40 are siblings.
    pub fn xeon_gold_6230() -> Self {
        Self {
            cpus: (0..80).collect(),
            core: |cpu| cpu % 40,
            last_level_cache: Some(|cpu| (3, cpu % 2)),
            numa_domain: Some(|cpu| cpu % 4),
            numa_distance: Some(|from, to| match (from == to, from % 2 == to % 2) {
                (true, _) => 10,
                (false, true) => 11,
                (false, false) => 21,
            }),
            package: Some(|cpu| cpu % 2),
            ..Self::silent()
        }
    }

    /// Two sockets with 64 cores each, without siblings, and one NUMA domain for
    /// each L3 cache. The numbers of the sockets are 36 and 8442.
    pub fn kunpeng_920() -> Self {
        Self {
            cpus: (0..128).collect(),
            core: |cpu| cpu,
            last_level_cache: Some(|cpu| (3, cpu / 32)),
            numa_domain: Some(|cpu| cpu / 32),
            numa_distance: Some(|from, to| {
                let rows = [
                    [10, 16, 32, 33],
                    [16, 10, 25, 32],
                    [32, 25, 10, 16],
                    [33, 32, 16, 10],
                ];
                rows[from][to]
            }),
            package: Some(|cpu| [36, 8442][cpu / 64]),
            capacity: Some(|_| 1024),
            ..Self::silent()
        }
    }

    /// A laptop. 6 performance cores with two threads each, 0-11, and 8
    /// efficiency cores, 12-19, on the same cache. Two of the fast cores are a
    /// little faster.
    pub fn core_i7_1370p() -> Self {
        Self {
            cpus: (0..20).collect(),
            core: |cpu| if cpu < 12 { cpu / 2 } else { cpu },
            max_mhz: Some(|cpu| match cpu {
                4 | 5 | 8 | 9 => 5200,
                0..12 => 5000,
                _ => 3900,
            }),
            ..Self::simple(20)
        }
    }
}

/// Written from documentation and published clock speeds.
impl Machine {
    /// A laptop with three kinds of cores: 6 performance cores with two threads
    /// each, 0-11, 8 efficiency cores, 12-19, and 2 low-power cores, 20-21. The
    /// last two have no L3 cache, and Linux lists them as efficiency cores.
    pub fn core_ultra_7_155h() -> Self {
        Self {
            cpus: (0..22).collect(),
            core: |cpu| if cpu < 12 { cpu / 2 } else { cpu },
            last_level_cache: Some(|cpu| if cpu < 20 { (3, 0) } else { (2, 1) }),
            capacity: Some(|_| 1024),
            max_mhz: Some(|cpu| match cpu {
                0..12 => 4800,
                12..20 => 3800,
                _ => 2500,
            }),
            hybrid_list: Some(|cpu| Some(if cpu < 12 { "cpu_core" } else { "cpu_atom" })),
            ..Self::simple(22)
        }
    }

    /// A laptop with 4 large cores, 0-7, and 8 compact ones, 8-23, each with a
    /// cache of their own. Only the frequency tells them apart.
    pub fn ryzen_ai_9_hx_370() -> Self {
        Self {
            cpus: (0..24).collect(),
            core: |cpu| cpu / 2,
            last_level_cache: Some(|cpu| (3, usize::from(cpu >= 8))),
            capacity: Some(|_| 1024),
            max_mhz: Some(|cpu| if cpu < 8 { 5157 } else { 3300 }),
            ..Self::simple(24)
        }
    }

    /// A virtual machine whose CPUs look like one processor each.
    pub fn virtual_machine(cpus: usize) -> Self {
        Self {
            last_level_cache: Some(|cpu| (3, cpu)),
            package: Some(|cpu| cpu),
            capacity: Some(|_| 1024),
            ..Self::simple(cpus)
        }
    }

    /// One core per CPU, one L3 cache, one NUMA domain, one socket.
    pub fn simple(cpus: usize) -> Self {
        Self {
            cpus: (0..cpus).collect(),
            last_level_cache: Some(|_| (3, 0)),
            numa_domain: Some(|_| 0),
            package: Some(|_| 0),
            ..Self::silent()
        }
    }

    /// The same with two threads per core, which have adjacent numbers.
    pub fn with_siblings(cpus: usize) -> Self {
        Self {
            core: |cpu| cpu / 2,
            ..Self::simple(cpus)
        }
    }

    /// No CPUs, and nothing that is known.
    fn silent() -> Self {
        Self {
            cpus: Vec::new(),
            core: |cpu| cpu,
            last_level_cache: None,
            numa_domain: None,
            numa_distance: None,
            package: None,
            capacity: None,
            max_mhz: None,
            hybrid_list: None,
        }
    }
}

impl Machine {
    pub fn topology(&self) -> Topology {
        self.write().topology(&self.those(|_| true))
    }

    /// The files in which Linux would describe this machine.
    pub fn write(&self) -> Files {
        let files = Files(tempfile::tempdir().expect("create a directory"));
        files.write("devices/system/cpu/online", self.those(|_| true));
        for &cpu in &self.cpus {
            let write = |file: &str, text: &dyn std::fmt::Display| {
                files.write(&format!("devices/system/cpu/cpu{cpu}/{file}"), text);
            };
            let siblings = self.those(|other| (self.core)(other) == (self.core)(cpu));
            write("topology/core_cpus_list", &siblings);
            match self.package {
                Some(package) => write("topology/physical_package_id", &package(cpu)),
                None => write("topology/physical_package_id", &-1),
            }
            if let Some(cache) = self.last_level_cache {
                write("cache/index0/level", &1);
                write("cache/index0/shared_cpu_list", &siblings);
                let sharing = self.those(|other| cache(other) == cache(cpu));
                write("cache/index1/level", &cache(cpu).0);
                write("cache/index1/shared_cpu_list", &sharing);
            }
            if let Some(capacity) = self.capacity {
                write("cpu_capacity", &capacity(cpu));
            }
            if let Some(max_mhz) = self.max_mhz {
                write("cpufreq/cpuinfo_max_freq", &(max_mhz(cpu) * 1000));
            }
        }
        if let Some(domain_of) = self.numa_domain {
            let domains = self.cpus.iter().map(|&cpu| domain_of(cpu) + 1).max();
            let domains = 0..domains.unwrap_or(0);
            for domain in domains.clone() {
                let dir = format!("devices/system/node/node{domain}");
                let cpus = self.those(|cpu| domain_of(cpu) == domain);
                files.write(&format!("{dir}/cpulist"), cpus);
                if let Some(distance) = self.numa_distance {
                    let row = domains.clone().map(|to| distance(domain, to).to_string());
                    let row = row.collect::<Vec<_>>().join(" ");
                    files.write(&format!("{dir}/distance"), row);
                }
            }
        }
        if let Some(list_of) = self.hybrid_list {
            for list in self.cpus.iter().filter_map(|&cpu| list_of(cpu)) {
                let cpus = self.those(|cpu| list_of(cpu) == Some(list));
                files.write(&format!("devices/{list}/cpus"), cpus);
            }
        }
        files
    }

    fn those(&self, belongs: impl Fn(usize) -> bool) -> CpuSet {
        let cpus = self.cpus.iter().copied().filter(|&cpu| belongs(cpu));
        cpus.map(CpuId).collect()
    }
}

/// A directory like `/sys` that is deleted when dropped.
pub struct Files(tempfile::TempDir);

impl Files {
    /// What a process finds that may use these CPUs.
    pub fn topology(&self, usable: &CpuSet) -> Topology {
        topology_at(self.0.path(), usable)
    }

    /// Create or replace a file, for example `devices/system/cpu/online`.
    pub fn write(&self, path: &str, text: impl std::fmt::Display) {
        let path = self.0.path().join(path);
        let dir = path.parent().expect("a file in the directory");
        fs::create_dir_all(dir).expect("create a directory");
        fs::write(path, format!("{text}\n")).expect("write a file");
    }

    /// A file or a directory.
    pub fn remove(&self, path: &str) {
        let path = self.0.path().join(path);
        let result = match path.is_dir() {
            true => fs::remove_dir_all(path),
            false => fs::remove_file(path),
        };
        result.expect("remove a file");
    }
}

/// The topology in a directory like `/sys`, for example a copy from another
/// machine.
pub fn topology_at(root: &Path, usable: &CpuSet) -> Topology {
    sysfs::topology_at(root, usable)
}

/// The set of CPUs in a list like `0-3,8`.
pub fn cpus(list: &str) -> CpuSet {
    list.parse().expect("a list of CPUs")
}
