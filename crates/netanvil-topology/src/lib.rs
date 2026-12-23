//! What this machine looks like, and which of its CPUs a thread may use.
//!
//! - [`Topology`]: which CPUs are threads of one physical core, and which cores
//!   share an L3 cache, a memory node and a socket.
//! - [`usable_cpus`], [`affinity`] and [`set_affinity`]: the CPUs on which a
//!   thread may run. [`CpuSet`] has no fixed size, unlike `cpu_set_t`, which
//!   ends at CPU 1023.
//!
//! This crate only states facts. What to run where is up to its users.
//!
//! ```
//! use netanvil_topology::{pin_current_thread, usable_cpus, L3, Topology};
//!
//! let topology = Topology::of_this_machine(&usable_cpus());
//! for domain in topology.domains() {
//!     let cache = match domain.l3 {
//!         L3::SharedFrom(first) => format!("L3 cache of CPU {first}"),
//!         L3::Absent => "no L3 cache".into(),
//!         L3::Unknown => "nobody knows about an L3 cache".into(),
//!     };
//!     println!("{cache}: {} physical cores", domain.cores.len());
//! }
//! for problem in topology.problems() {
//!     println!("not everything is known: {problem}");
//! }
//!
//! // On which memory node is a CPU?
//! let cpu = topology.cpus().next().unwrap();
//! println!("CPU {} is on node {:?}", cpu.id, cpu.node);
//!
//! let id = cpu.id;
//! std::thread::spawn(move || pin_current_thread(id)).join().unwrap()?;
//! # Ok::<(), std::io::Error>(())
//! ```
//!
//! # What is not known
//!
//! Firmware, hypervisors and containers do not always tell everything, and other
//! systems than Linux tell nothing. Such a fact is `None` or [`L3::Unknown`],
//! never a guess. If a source is unreadable or contradicts itself, the fact is
//! unknown for all CPUs, and [`Topology::problems`] says why. In a virtual
//! machine, all facts are only as good as what the hypervisor makes up.
//!
//! A process often may not use all CPUs of a core, for example after `taskset -c
//! 0-7` on a machine where CPU 8 is the second thread of CPU 0. Then
//! [`Core::outside`] names the others. Whether something runs on them is not
//! known, and neither is who else uses an L3 cache or a node.
//!
//! # Tests
//!
//! [`Sysfs`] reads any directory. With the feature `testing`, the module
//! `testing` makes such directories for machines that do not exist.

mod affinity;
mod cpu_set;
mod sysfs;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
mod topology;

pub use affinity::{affinity, current_cpu, pin_current_thread, set_affinity, usable_cpus, Thread};
pub use cpu_set::{format_cpu_list, parse_cpu_list, CpuSet, ParseCpuListError};
pub use sysfs::Sysfs;
pub use topology::{Core, Cpu, Domain, Topology, L3};

/// A CPU as the operating system counts them: one hardware thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CpuId(pub usize);

/// A physical core, by the first of its CPUs, whether usable or not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CoreId(pub CpuId);

/// A NUMA node: CPUs and the memory that is close to them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NumaNodeId(pub usize);

/// A socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PackageId(pub usize);

macro_rules! display_as_number {
    ($($id:ty),*) => {$(
        impl std::fmt::Display for $id {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                self.0.fmt(f)
            }
        }
    )*};
}
display_as_number!(CpuId, CoreId, NumaNodeId, PackageId);
