//! What a machine consists of.

use std::collections::BTreeMap;
use std::path::Path;

use crate::{
    affinity, sysfs, CacheId, CoreId, CoreKindId, CpuId, CpuSet, NumaDomainId, PackageId, Thread,
};

/// The hardware of a machine, as far as the operating system describes it.
///
/// Covers all CPUs that are online, and not only those that this process may use:
/// see [`affinity`] for these.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Topology {
    pub(crate) cpus: CpuSet,
    pub(crate) cores: Vec<Core>,
    pub(crate) knows_siblings: bool,
    pub(crate) core_kinds: Vec<CoreKind>,
    pub(crate) last_level_caches: Vec<Cache>,
    pub(crate) numa_domains: Vec<NumaDomain>,
    pub(crate) numa_distances: BTreeMap<(NumaDomainId, NumaDomainId), u32>,
    pub(crate) packages: Vec<Package>,
    pub(crate) problems: Vec<String>,
}

/// A physical core: the one thing that is inside exactly one of everything else.
/// `None` means that it is not known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Core {
    pub id: CoreId,
    /// Its hardware threads, also called siblings. Just one CPU if they are not
    /// known, see [`Topology::knows_siblings`].
    pub cpus: CpuSet,
    pub kind: Option<CoreKindId>,
    pub last_level_cache: Option<CacheId>,
    pub numa_domain: Option<NumaDomainId>,
    pub package: Option<PackageId>,
}

/// Cores that are about equally fast, as far as Linux can tell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreKind {
    pub id: CoreKindId,
    pub cpus: CpuSet,
    /// The kernel's own figure for the fastest of them, where 1024 is the fastest
    /// core of the machine. **Can be 1024 for all kinds**: then the kernel does
    /// not use it to tell them apart.
    pub capacity: Option<u32>,
    /// The maximum frequency of the fastest of them.
    pub max_mhz: Option<u32>,
}

/// The outermost cache of its cores: the L3 cache if they have one. Some small
/// cores only share an L2 cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cache {
    pub id: CacheId,
    pub level: u8,
    pub cpus: CpuSet,
}

/// CPUs and the memory that is close to them. Linux and `numactl` call it a node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NumaDomain {
    pub id: NumaDomainId,
    /// Empty if there is only memory, for example that of a graphics card.
    pub cpus: CpuSet,
}

/// A processor package, which sits in one socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    pub id: PackageId,
    pub cpus: CpuSet,
}

/// Every CPU in any of the lists is also in [`Self::cpus`]. An empty list means
/// that nothing is known. If that is so for some cores only, these are in none of
/// the entries.
impl Topology {
    /// The topology of this machine. Reads about ten files for each core, which
    /// takes in the order of 0.1 ms.
    ///
    /// Never fails: what cannot be found out is unknown. Every CPU that the
    /// calling thread may use is there, even if a container claims that only
    /// others are online.
    pub fn detect() -> Self {
        let usable = affinity(Thread::Current).unwrap_or_else(|_| {
            // No affinity on this system, so any CPU can be used.
            let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
            (0..cpus).map(CpuId).collect()
        });
        sysfs::topology_at(Path::new("/sys"), &usable)
    }

    pub fn cpus(&self) -> &CpuSet {
        &self.cpus
    }

    /// In the order of their first CPUs.
    pub fn cores(&self) -> &[Core] {
        &self.cores
    }

    /// `None` if there is no such CPU.
    pub fn core_of(&self, cpu: CpuId) -> Option<&Core> {
        self.cores.iter().find(|core| core.cpus.contains(cpu))
    }

    /// Whether it is known which CPUs are threads of one physical core. If not,
    /// every CPU is listed as a core of its own.
    pub fn knows_siblings(&self) -> bool {
        self.knows_siblings
    }

    /// The fastest first. A single one means that Linux sees no difference between
    /// the cores of this machine.
    pub fn core_kinds(&self) -> &[CoreKind] {
        &self.core_kinds
    }

    /// In the order of their first CPUs.
    pub fn last_level_caches(&self) -> &[Cache] {
        &self.last_level_caches
    }

    /// In the order of their numbers, which can have gaps.
    pub fn numa_domains(&self) -> &[NumaDomain] {
        &self.numa_domains
    }

    /// In the order of their numbers.
    pub fn packages(&self) -> &[Package] {
        &self.packages
    }

    /// How far the CPUs of one NUMA domain are from the memory of another: 10
    /// within a domain, and more the farther it is.
    ///
    /// This is what the firmware claims. It can be the same for all domains, or
    /// differ between the two directions. `None` if it claims nothing, or if there
    /// is no such domain.
    pub fn numa_distance(&self, from: NumaDomainId, to: NumaDomainId) -> Option<u32> {
        let exists = |id| self.numa_domains.iter().any(|domain| domain.id == id);
        match from == to && exists(from) {
            true => Some(10),
            false => self.numa_distances.get(&(from, to)).copied(),
        }
    }

    /// Why something is unknown, for people. Not everything that is unknown is a
    /// problem: a kernel without NUMA support has no NUMA domains, for example.
    pub fn problems(&self) -> &[String] {
        &self.problems
    }
}
