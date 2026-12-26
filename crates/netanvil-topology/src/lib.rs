//! What the hardware of this machine looks like, and which of its CPUs a thread
//! may use.
//!
//! These are two questions with independent answers:
//!
//! - [`Topology`] describes the **whole machine**: its physical cores, and the
//!   caches, NUMA domains, packages and kinds of cores that they belong to.
//! - [`affinity`] is the set of CPUs that **a thread may use**. [`set_affinity`]
//!   changes it.
//!
//! Both are in terms of [`CpuSet`]s, which can be combined:
//!
//! ```
//! use netanvil_topology::{affinity, Thread, Topology};
//!
//! let topology = Topology::detect();
//! let usable = affinity(Thread::Current)?;
//!
//! for core in topology.cores() {
//!     let ours = &core.cpus & &usable;
//!     let foreign = &core.cpus - &usable;
//!     if !ours.is_empty() && !foreign.is_empty() {
//!         println!("what others run on CPUs {foreign} slows down {ours}");
//!     }
//! }
//! for cache in topology.last_level_caches() {
//!     let ours = &cache.cpus & &usable;
//!     if !ours.is_empty() {
//!         println!("threads on CPUs {ours} share an L{} cache", cache.level);
//!     }
//! }
//! # Ok::<(), std::io::Error>(())
//! ```
//!
//! This crate only states facts. What to run where is up to its users.
//!
//! # Not a tree
//!
//! A physical core has one last-level cache, is in one NUMA domain and one
//! package, and is of one kind. There is no order between these four. Some servers
//! have several L3 caches in a NUMA domain, others have several NUMA domains on one
//! L3 cache, and laptops have fast and slow cores on the same cache. So ask for
//! what matters, for example a common cache, and do not conclude it from something
//! else.
//!
//! # What happens now
//!
//! [`usage`] tells what the CPUs and threads do: how long a thread had to wait for a
//! CPU, and which programs use it.
//!
//! # What is not known
//!
//! Firmware, hypervisors and containers do not always tell everything, and other
//! systems than Linux tell nothing. Such a fact is `None`, or it is missing in the
//! list of caches, NUMA domains and so on. It is never a guess.
//! [`Topology::problems`] says why, if there is more to say. In a virtual machine,
//! all facts are only as good as what the hypervisor makes up.
//!
//! # Tests
//!
//! The feature `testing` adds a module of that name with machines to test with.
//! Some are recordings of real ones.

mod affinity;
mod cpu_set;
mod kinds;
mod sysfs;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
mod topology;
pub mod usage;

pub use affinity::{affinity, current_cpu, pin_current_thread, set_affinity, Thread};
pub use cpu_set::{format_cpu_list, parse_cpu_list, CpuSet, ParseCpuListError};
pub use topology::{Cache, Core, CoreKind, NumaDomain, Package, Topology};

/// A CPU as the operating system counts them: one hardware thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CpuId(pub usize);

/// A physical core, by the first of its CPUs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CoreId(pub CpuId);

/// A kind of core. 0 is the fastest of the machine: a smaller one is faster.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CoreKindId(pub usize);

/// A last-level cache, by the first of its CPUs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CacheId(pub CpuId);

/// A NUMA domain, by the number that Linux gives to what it calls a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NumaDomainId(pub usize);

/// A package, by the number that Linux has for it. Can be any number.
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
display_as_number!(CpuId, CoreId, CoreKindId, CacheId, NumaDomainId, PackageId);
