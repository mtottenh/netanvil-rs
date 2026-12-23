//! What Linux says about the hardware.
//!
//! The lists of the kernel are taken as they are, even if they name CPUs that are
//! not online according to another file. In a container, that file can be made up,
//! while all others are those of the host. The kernel itself leaves CPUs that are
//! offline out of its lists. Only old versions list them in NUMA domains, so a CPU
//! without a `topology` directory does not count, unless it is usable.

use std::collections::BTreeMap;
use std::fmt::Display;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::kinds::{rank, Evidence};
use crate::{
    Cache, CacheId, Core, CoreId, CoreKind, CoreKindId, CpuId, CpuSet, NumaDomain, NumaDomainId,
    Package, PackageId, Topology,
};

/// The drivers for hybrid processors from Intel list the CPUs of each kind. Here
/// the fastest come first.
const HYBRID_LISTS: [&str; 3] = ["cpu_core", "cpu_atom", "cpu_lowpower"];

/// The error is a problem in words for people.
type Fact<T> = Result<T, String>;

/// The distance from one domain to the memory of another.
type Distances = BTreeMap<(NumaDomainId, NumaDomainId), u32>;

/// Read the topology from a directory like `/sys`. The usable CPUs are part of it
/// in any case.
pub(crate) fn topology_at(root: &Path, usable: &CpuSet) -> Topology {
    let mut sysfs = Sysfs {
        root,
        problems: Vec::new(),
    };
    let online = sysfs.unless_wrong("online CPUs", sysfs.online());
    let mut numa_domains = sysfs.unless_wrong("NUMA domain", sysfs.numa_domains());
    let numa_distances = sysfs.unless_wrong("NUMA distance", sysfs.numa_distances(&numa_domains));

    let listed = numa_domains.iter().map(|domain| &domain.cpus);
    let cpus = union(listed.chain(&online).chain([usable]));
    let offline = |sysfs: &Sysfs, cpu| !usable.contains(cpu) && sysfs.is_offline(cpu);
    let (found, knows_siblings) = match sysfs.cores(&cpus, offline, Sysfs::siblings) {
        Ok(found) => (found, true),
        Err(problem) => {
            sysfs.report("siblings", problem);
            // This cannot fail.
            let found = sysfs.cores(&cpus, offline, |_, cpu| Ok(CpuSet::from_iter([cpu])));
            (found.unwrap_or_default(), false)
        }
    };
    let online = union(found.iter().map(|core| &core.cpus));
    for domain in &mut numa_domains {
        domain.cpus = &domain.cpus & &online;
    }
    let last_level_caches = sysfs.unless_wrong("last-level cache", distinct_caches(&found));

    let caches = sysfs.column("last-level cache", &found, |core| {
        let mut caches = last_level_caches.iter();
        Some(caches.find(|cache| core.cpus.is_subset(&cache.cpus))?.id)
    });
    let domains = sysfs.column("NUMA domain", &found, |core| {
        let mut domains = numa_domains.iter();
        Some(domains.find(|domain| core.cpus.is_subset(&domain.cpus))?.id)
    });
    let packages = sysfs.column("package", &found, |core| core.package);
    let capacities = sysfs.column("capacity", &found, |core| core.capacity);
    let max_khz = sysfs.column("maximum frequency", &found, |core| core.max_khz);
    let evidence = Evidence {
        capacity: capacities.into_iter().collect(),
        list: sysfs.hybrid_lists(&found),
        max_khz: max_khz.into_iter().collect(),
    };
    let kinds = rank(&evidence);

    let cores = found.into_iter().enumerate().map(|(index, core)| Core {
        id: core.id,
        cpus: core.cpus,
        kind: kinds.as_ref().map(|kinds| CoreKindId(kinds[index])),
        last_level_cache: caches[index],
        numa_domain: domains[index],
        package: packages[index],
    });
    let cores: Vec<_> = cores.collect();
    let fastest = |figures: &Option<Vec<u32>>, kind| {
        let figures = cores.iter().zip(figures.as_ref()?);
        let figures = figures.filter(|(core, _)| core.kind == Some(kind));
        figures.map(|(_, &figure)| figure).max()
    };
    let core_kinds = group_by(&cores, |core| core.kind).map(|(id, cpus)| CoreKind {
        id,
        cpus,
        capacity: fastest(&evidence.capacity, id),
        max_mhz: fastest(&evidence.max_khz, id).map(|khz| khz / 1000),
    });
    let packages = group_by(&cores, |core| core.package).map(|(id, cpus)| Package { id, cpus });
    Topology {
        cpus: online,
        knows_siblings,
        core_kinds: core_kinds.collect(),
        last_level_caches,
        numa_domains,
        numa_distances,
        packages: packages.collect(),
        problems: sysfs.problems.into_iter().map(|(_, text)| text).collect(),
        cores,
    }
}

/// A physical core, and what the files of one of its CPUs say.
struct Found {
    id: CoreId,
    cpus: CpuSet,
    last_level_cache: Option<Cache>,
    package: Option<PackageId>,
    capacity: Option<u32>,
    max_khz: Option<u32>,
}

struct Sysfs<'a> {
    root: &'a Path,
    /// What each is about, and what is wrong. One of each is enough: hundreds of
    /// CPUs can have the same problem.
    problems: Vec<(&'static str, String)>,
}

impl Sysfs<'_> {
    fn report(&mut self, what: &'static str, problem: String) {
        if self.problems.iter().all(|(other, _)| *other != what) {
            self.problems.push((what, problem));
        }
    }

    /// Otherwise it is the default, which means that nothing is known.
    fn unless_wrong<T: Default>(&mut self, what: &'static str, fact: Fact<T>) -> T {
        fact.unwrap_or_else(|problem| {
            self.report(what, problem);
            T::default()
        })
    }

    /// One fact about each core. It is a problem if it is known about some only.
    /// If it is about none, that is not: some machines just do not tell.
    fn column<T>(
        &mut self,
        what: &'static str,
        cores: &[Found],
        fact: impl Fn(&Found) -> Option<T>,
    ) -> Vec<Option<T>> {
        let column: Vec<_> = cores.iter().map(fact).collect();
        let unknown = cores.iter().zip(&column).filter(|(_, fact)| fact.is_none());
        let unknown = union(unknown.map(|(core, _)| &core.cpus));
        if !unknown.is_empty() && column.iter().any(Option::is_some) {
            self.report(what, format!("the {what} of CPUs {unknown} is unknown"));
        }
        column
    }

    /// The physical cores of these CPUs, and those that share a cache with them.
    /// Fails if it is not clear which CPUs form a core.
    fn cores(
        &mut self,
        cpus: &CpuSet,
        is_offline: impl Fn(&Self, CpuId) -> bool,
        siblings: fn(&Self, CpuId) -> Fact<CpuSet>,
    ) -> Fact<Vec<Found>> {
        let mut cpus = cpus.clone();
        let mut seen = CpuSet::new();
        let mut offline = CpuSet::new();
        let mut cores: Vec<Found> = Vec::new();
        while let Some(cpu) = (&cpus - &seen).first() {
            if is_offline(self, cpu) {
                offline = &offline | &CpuSet::from_iter([cpu]);
                seen = &seen | &offline;
                continue;
            }
            let siblings = siblings(self, cpu)?;
            let cache = self.last_level_cache(cpu, &siblings);
            let cache = self.unless_wrong("last-level cache", cache);
            seen = &seen | &siblings;
            if let Some(cache) = &cache {
                cpus = &cpus | &cache.cpus;
            }
            cores.push(Found {
                id: CoreId(siblings.first().unwrap_or(cpu)),
                cpus: siblings,
                last_level_cache: cache,
                package: self.unless_wrong("package", self.package(cpu)),
                capacity: self.unless_wrong("capacity", self.number(cpu, "cpu_capacity")),
                max_khz: self.unless_wrong(
                    "maximum frequency",
                    self.number(cpu, "cpufreq/cpuinfo_max_freq"),
                ),
            });
        }
        for cache in cores.iter_mut().flat_map(|core| &mut core.last_level_cache) {
            cache.cpus = &cache.cpus - &offline;
            cache.id = cache.cpus.first().map_or(cache.id, CacheId);
        }
        disjoint("core", cores.iter().map(|core| &core.cpus))?;
        cores.sort_by_key(|core| core.id);
        Ok(cores)
    }

    fn online(&self) -> Fact<Option<CpuSet>> {
        read(&self.root.join("devices/system/cpu/online"))
    }

    fn cpu(&self, cpu: CpuId) -> PathBuf {
        self.root.join(format!("devices/system/cpu/cpu{cpu}"))
    }

    fn is_offline(&self, cpu: CpuId) -> bool {
        matches!(self.cpu(cpu).join("topology").try_exists(), Ok(false))
    }

    /// Zero means that the firmware or the driver does not know.
    fn number(&self, cpu: CpuId, file: &str) -> Fact<Option<u32>> {
        let number = read(&self.cpu(cpu).join(file))?;
        Ok(number.filter(|number| *number != 0))
    }

    fn siblings(&self, cpu: CpuId) -> Fact<CpuSet> {
        let dir = self.cpu(cpu).join("topology");
        // The second name is that of kernels before 5.3.
        for name in ["core_cpus_list", "thread_siblings_list"] {
            if let Some(cpus) = read_list_with(&CpuSet::from_iter([cpu]), &dir.join(name))? {
                return Ok(cpus);
            }
        }
        let dir = dir.display();
        Err(format!("no list of the siblings of CPU {cpu} in {dir}"))
    }

    /// The one with the highest level. Contains the whole core.
    fn last_level_cache(&self, cpu: CpuId, siblings: &CpuSet) -> Fact<Option<Cache>> {
        let mut last = None;
        for index in 0.. {
            let dir = self.cpu(cpu).join(format!("cache/index{index}"));
            let Some(level) = read::<u8>(&dir.join("level"))? else {
                break;
            };
            if last.as_ref().is_none_or(|(highest, _)| level > *highest) {
                last = Some((level, dir));
            }
        }
        let Some((level, dir)) = last else {
            return Ok(None);
        };
        let cpus = read_list_with(siblings, &dir.join("shared_cpu_list"))?;
        Ok(cpus.map(|cpus| Cache {
            id: CacheId(cpus.first().unwrap_or(cpu)),
            level,
            cpus,
        }))
    }

    fn package(&self, cpu: CpuId) -> Fact<Option<PackageId>> {
        let id: Option<i64> = read(&self.cpu(cpu).join("topology/physical_package_id"))?;
        // It is -1 if the firmware does not tell.
        Ok(id.and_then(|id| usize::try_from(id).ok()).map(PackageId))
    }

    fn numa_domains(&self) -> Fact<Vec<NumaDomain>> {
        let dir = self.root.join("devices/system/node");
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            // A kernel without support for NUMA.
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(format!("cannot read {}: {e}", dir.display())),
        };
        let number = |entry: fs::DirEntry| -> Option<usize> {
            let name = entry.file_name();
            name.to_str()?.strip_prefix("node")?.parse().ok()
        };
        let mut numbers: Vec<_> = entries.flatten().filter_map(number).collect();
        numbers.sort_unstable();
        let mut domains = Vec::new();
        for number in numbers {
            let cpus = read(&dir.join(format!("node{number}/cpulist")))?;
            domains.push(NumaDomain {
                id: NumaDomainId(number),
                cpus: cpus.unwrap_or_default(),
            });
        }
        disjoint("NUMA domain", domains.iter().map(|domain| &domain.cpus))?;
        Ok(domains)
    }

    fn numa_distances(&self, domains: &[NumaDomain]) -> Fact<Distances> {
        let mut distances = Distances::new();
        for from in domains {
            let file = format!("devices/system/node/node{}/distance", from.id);
            let path = self.root.join(file);
            let Some(row) = read::<String>(&path)? else {
                continue;
            };
            // One column for each domain that there is, whatever their numbers.
            let row: Vec<_> = row.split_whitespace().collect();
            if row.len() != domains.len() {
                let (path, columns, domains) = (path.display(), row.len(), domains.len());
                return Err(format!(
                    "{path} has {columns} columns for {domains} domains"
                ));
            }
            for (to, distance) in domains.iter().zip(row) {
                distances.insert((from.id, to.id), parse(distance, &path)?);
            }
        }
        Ok(distances)
    }

    /// In which of the lists each core is. `None` without such lists.
    fn hybrid_lists(&mut self, cores: &[Found]) -> Option<Vec<usize>> {
        let list = |name| read(&self.root.join("devices").join(name).join("cpus"));
        let lists: Fact<Vec<Option<CpuSet>>> = HYBRID_LISTS.into_iter().map(list).collect();
        let lists = self.unless_wrong("kind", lists);
        if lists.iter().all(Option::is_none) {
            return None;
        }
        let lists: Vec<_> = lists.into_iter().map(Option::unwrap_or_default).collect();
        let unlisted = &union(cores.iter().map(|core| &core.cpus)) - &union(&lists);
        if !unlisted.is_empty() {
            self.report(
                "kind",
                format!("CPUs {unlisted} are in none of Intel's lists of fast and slow cores"),
            );
        }
        let position = |core: &Found| {
            let mut lists = lists.iter();
            lists.position(|list| core.cpus.is_subset(list))
        };
        // New low-power cores are left out by kernels that do not know them.
        let last = lists.len();
        let positions = cores.iter().map(|core| position(core).unwrap_or(last));
        Some(positions.collect())
    }
}

/// Each of them once, although many cores share them.
fn distinct_caches(cores: &[Found]) -> Fact<Vec<Cache>> {
    let caches = cores
        .iter()
        .filter_map(|core| core.last_level_cache.clone());
    let mut caches: Vec<_> = caches.collect();
    caches.sort_by_key(|cache| cache.id);
    caches.dedup();
    disjoint("last-level cache", caches.iter().map(|cache| &cache.cpus))?;
    Ok(caches)
}

fn disjoint<'a>(what: &str, groups: impl IntoIterator<Item = &'a CpuSet>) -> Fact<()> {
    let mut seen = CpuSet::new();
    for cpus in groups {
        let twice = &seen & cpus;
        if !twice.is_empty() {
            return Err(format!("CPUs {twice} are in more than one {what}"));
        }
        seen = &seen | cpus;
    }
    Ok(())
}

fn union<'a>(sets: impl IntoIterator<Item = &'a CpuSet>) -> CpuSet {
    let sets = sets.into_iter();
    sets.fold(CpuSet::new(), |all, set| &all | set)
}

/// The CPUs of the cores that have the same key.
fn group_by<K: Ord>(
    cores: &[Core],
    key: impl Fn(&Core) -> Option<K>,
) -> impl Iterator<Item = (K, CpuSet)> {
    let mut groups = BTreeMap::new();
    for core in cores {
        if let Some(key) = key(core) {
            let cpus: &mut CpuSet = groups.entry(key).or_default();
            *cpus = &*cpus | &core.cpus;
        }
    }
    groups.into_iter()
}

/// `None` if there is no such file.
fn read<T: FromStr<Err: Display>>(path: &Path) -> Fact<Option<T>> {
    match fs::read_to_string(path) {
        Ok(text) => parse(&text, path).map(Some),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

fn parse<T: FromStr<Err: Display>>(text: &str, path: &Path) -> Fact<T> {
    // Some kernels end lists with a NUL.
    let text = text.trim_matches(|c: char| c.is_whitespace() || c == '\0');
    let value = text.parse();
    value.map_err(|e| format!("{}: {e}", path.display()))
}

/// A list in which these CPUs must be.
fn read_list_with(cpus: &CpuSet, path: &Path) -> Fact<Option<CpuSet>> {
    let list: Option<CpuSet> = read(path)?;
    match &list {
        Some(list) if !cpus.is_subset(list) => {
            let missing = cpus - list;
            Err(format!("CPUs {missing} are missing in {}", path.display()))
        }
        _ => Ok(list),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{cpus, Machine};

    const CPU: &str = "devices/system/cpu";
    const NODE: &str = "devices/system/node";
    const NOTHING: [&str; 0] = [];

    fn lists<'a>(groups: impl IntoIterator<Item = &'a CpuSet>) -> Vec<String> {
        groups.into_iter().map(CpuSet::to_string).collect()
    }

    fn cores(topology: &Topology) -> Vec<String> {
        lists(topology.cores().iter().map(|core| &core.cpus))
    }

    fn kinds(topology: &Topology) -> Vec<String> {
        lists(topology.core_kinds().iter().map(|kind| &kind.cpus))
    }

    fn caches(topology: &Topology) -> Vec<String> {
        lists(topology.last_level_caches().iter().map(|cache| &cache.cpus))
    }

    fn numa_domains(topology: &Topology) -> Vec<String> {
        lists(topology.numa_domains().iter().map(|domain| &domain.cpus))
    }

    fn packages(topology: &Topology) -> Vec<String> {
        lists(topology.packages().iter().map(|package| &package.cpus))
    }

    #[test]
    fn several_caches_in_a_numa_domain() {
        let topology = Machine::epyc_7451().topology();
        assert_eq!(topology.problems(), NOTHING);
        assert_eq!(*topology.cpus(), cpus("0-95"));
        assert_eq!(topology.cores().len(), 48);
        assert_eq!(topology.last_level_caches().len(), 16);
        assert_eq!(caches(&topology)[..2], ["0-2,48-50", "3-5,51-53"]);
        assert_eq!(topology.numa_domains().len(), 8);
        assert_eq!(numa_domains(&topology)[0], "0-5,48-53");
        assert_eq!(packages(&topology), ["0-23,48-71", "24-47,72-95"]);

        let core = Core {
            id: CoreId(CpuId(47)),
            cpus: cpus("47,95"),
            kind: Some(CoreKindId(0)),
            last_level_cache: Some(CacheId(CpuId(45))),
            numa_domain: Some(NumaDomainId(7)),
            package: Some(PackageId(1)),
        };
        assert_eq!(topology.core_of(CpuId(95)), Some(&core));
        assert_eq!(topology.core_of(CpuId(96)), None);
    }

    #[test]
    fn several_numa_domains_on_a_cache() {
        let topology = Machine::xeon_gold_6230().topology();
        assert_eq!(topology.problems(), NOTHING);
        assert_eq!(topology.last_level_caches().len(), 2);
        assert_eq!(topology.numa_domains().len(), 4);
        let core = |cpu| topology.core_of(CpuId(cpu)).unwrap();
        assert_eq!(core(0).last_level_cache, core(2).last_level_cache);
        assert_ne!(core(0).numa_domain, core(2).numa_domain);
        let distance = |to| topology.numa_distance(NumaDomainId(0), NumaDomainId(to));
        assert_eq!(
            [0, 1, 2, 3, 4].map(distance),
            [Some(10), Some(21), Some(11), Some(21), None]
        );
        // Nothing says how fast the cores are, and that is not the same as equal.
        assert_eq!(kinds(&topology), NOTHING);
        assert_eq!(core(0).kind, None);
    }

    #[test]
    fn several_kinds_of_cores_on_a_cache() {
        let topology = Machine::core_i7_1370p().topology();
        assert_eq!(topology.problems(), NOTHING);
        assert_eq!(caches(&topology), ["0-19"]);
        assert_eq!(kinds(&topology), ["0-11", "12-19"]);
        assert_eq!(
            topology.core_of(CpuId(12)).unwrap().kind,
            Some(CoreKindId(1))
        );
        let speeds = topology.core_kinds().iter();
        let speeds = speeds.map(|kind| (kind.capacity, kind.max_mhz));
        assert_eq!(
            speeds.collect::<Vec<_>>(),
            [(None, Some(5200)), (None, Some(3900))]
        );

        let topology = Machine::ryzen_ai_9_hx_370().topology();
        assert_eq!(kinds(&topology), ["0-7", "8-23"]);
        assert_eq!(topology.core_kinds()[1].capacity, Some(1024));

        // The slowest cores have no L3 cache.
        let mut machine = Machine::core_ultra_7_155h();
        let topology = machine.topology();
        assert_eq!(topology.problems(), NOTHING);
        assert_eq!(kinds(&topology), ["0-11", "12-19", "20-21"]);
        assert_eq!(caches(&topology), ["0-19", "20-21"]);
        assert_eq!(topology.last_level_caches()[1].level, 2);

        // Newer kernels have a list for them. Others may not know them.
        machine.max_mhz = None;
        assert_eq!(kinds(&machine.topology()), ["0-11", "12-21"]);
        machine.hybrid_list = Some(|cpu| match cpu {
            0..12 => Some("cpu_core"),
            12..20 => Some("cpu_atom"),
            _ => Some("cpu_lowpower"),
        });
        assert_eq!(kinds(&machine.topology()), ["0-11", "12-19", "20-21"]);
        machine.hybrid_list = Some(|cpu| match cpu {
            0..12 => Some("cpu_core"),
            12..20 => Some("cpu_atom"),
            _ => None,
        });
        let topology = machine.topology();
        assert_eq!(kinds(&topology), ["0-11", "12-19", "20-21"]);
        assert_eq!(
            topology.problems(),
            ["CPUs 20-21 are in none of Intel's lists of fast and slow cores"]
        );
    }

    /// Like a POWER9 server with memory on graphics cards.
    #[test]
    fn numa_domains_with_gaps_and_without_cpus() {
        let machine = Machine {
            numa_domain: None,
            ..Machine::simple(4)
        };
        let files = machine.write();
        for (number, list, distance) in [
            (0, "0-1", "10 40 80"),
            (8, "2-3", "41 10 80"),
            (250, "", "80 80 10"),
        ] {
            files.write(&format!("{NODE}/node{number}/cpulist"), list);
            files.write(&format!("{NODE}/node{number}/distance"), distance);
        }
        let topology = files.topology(&cpus("0-3"));
        assert_eq!(topology.problems(), NOTHING);
        assert_eq!(numa_domains(&topology), ["0-1", "2-3", ""]);
        let distance = |from, to| topology.numa_distance(NumaDomainId(from), NumaDomainId(to));
        assert_eq!(distance(0, 8), Some(40));
        assert_eq!(distance(8, 0), Some(41));
        assert_eq!(distance(0, 250), Some(80));

        let with_row = |row: &str| {
            files.write(&format!("{NODE}/node8/distance"), row);
            files.topology(&cpus("0-3"))
        };
        for (row, columns) in [("41 10 80 80", 4), ("41 10", 2)] {
            let problem = format!("distance has {columns} columns for 3 domains");
            assert!(with_row(row).problems()[0].ends_with(&problem));
        }
        let topology = with_row("41 10");
        assert_eq!(
            topology.numa_distance(NumaDomainId(0), NumaDomainId(8)),
            None
        );
        // This one is so by definition.
        assert_eq!(
            topology.numa_distance(NumaDomainId(8), NumaDomainId(8)),
            Some(10)
        );
        assert_eq!(
            topology.numa_distance(NumaDomainId(1), NumaDomainId(1)),
            None
        );
    }

    /// Some containers say that they have CPUs 0-3, whichever they really have.
    /// Everything else is as on the host.
    #[test]
    fn the_list_of_online_cpus_is_made_up() {
        let mut machine = Machine {
            cpus: (0..128).collect(),
            core: |cpu| cpu % 64,
            last_level_cache: None,
            numa_domain: None,
            ..Machine::simple(0)
        };
        let made_up = |machine: &Machine, usable| {
            let files = machine.write();
            files.write(&format!("{CPU}/online"), "0-3");
            let topology = files.topology(&cpus(usable));
            assert_eq!(topology.problems(), NOTHING);
            topology
        };
        let topology = made_up(&machine, "8-11");
        let core = topology.core_of(CpuId(8)).unwrap();
        // Something else can run on CPU 72, which is in neither list.
        assert_eq!((&core.cpus - &cpus("8-11")).to_string(), "72");
        assert_eq!(topology.cpus().to_string(), "0-3,8-11,64-67,72-75");
        // Cores have the name of their first CPU even if it is not.
        let topology = made_up(&machine, "72");
        assert_eq!(cores(&topology), ["0,64", "1,65", "2,66", "3,67", "8,72"]);

        // Other lists lead to more CPUs.
        machine.last_level_cache = Some(|cpu| (3, cpu % 64 / 8));
        assert_eq!(made_up(&machine, "72").cpus().to_string(), "0-15,64-79");
        // CPU 72 is found after 20, but belongs to core 8.
        let topology = made_up(&machine, "20,72");
        assert_eq!(topology.cpus().to_string(), "0-23,64-87");
        assert!(topology.cores().is_sorted_by_key(|core| core.id));
        machine.numa_domain = Some(|cpu| cpu % 64 / 32);
        assert_eq!(made_up(&machine, "72"), machine.topology());
    }

    #[test]
    fn the_whole_machine_whatever_we_may_use() {
        let files = Machine::epyc_7451().write();
        let topology = files.topology(&cpus("3,51"));
        assert_eq!(topology, Machine::epyc_7451().topology());
    }

    #[test]
    fn numbers_with_gaps_and_beyond_1024() {
        let machine = Machine {
            cpus: (0..1280).chain(2000..2008).collect(),
            core: |cpu| cpu % 640,
            last_level_cache: None,
            ..Machine::simple(0)
        };
        let topology = machine.topology();
        assert_eq!(topology.problems(), NOTHING);
        assert_eq!(topology.cpus().len(), 1288);
        assert_eq!(topology.cores().len(), 640);
        assert_eq!(numa_domains(&topology), ["0-1279,2000-2007"]);
        let core = topology.core_of(CpuId(2000)).unwrap();
        assert_eq!(core.cpus.to_string(), "80,720,2000");
    }

    #[test]
    fn offline_cpus_are_not_there() {
        let machine = Machine {
            cpus: vec![0, 1, 2, 4, 5, 8, 9, 10, 12],
            core: |cpu| cpu % 8,
            ..Machine::simple(0)
        };
        let topology = machine.topology();
        assert_eq!(topology.problems(), NOTHING);
        assert_eq!(cores(&topology), ["0,8", "1,9", "2,10", "4,12", "5"]);
        assert_eq!(caches(&topology), ["0-2,4-5,8-10,12"]);

        // Old kernels still list them in some files.
        let files = machine.write();
        files.write(&format!("{NODE}/node0/cpulist"), "0-15");
        for cpu in &machine.cpus {
            let file = format!("{CPU}/cpu{cpu}/cache/index1/shared_cpu_list");
            files.write(&file, "0-15");
        }
        let usable = topology.cpus();
        assert_eq!(files.topology(usable), topology);
        // A CPU that can be used is there, whatever the files say.
        let topology = files.topology(&(usable | &cpus("3")));
        assert!(topology.core_of(CpuId(3)).is_some());
        assert!(!topology.knows_siblings());
        assert!(topology.problems()[0].contains("the siblings of CPU 3"));
    }

    #[test]
    fn a_speed_of_zero_is_not_known() {
        let topology = Machine {
            capacity: Some(|_| 0),
            max_mhz: Some(|cpu| if cpu == 0 { 0 } else { 3000 }),
            ..Machine::simple(4)
        }
        .topology();
        assert_eq!(kinds(&topology), NOTHING);
        let expected = "the maximum frequency of CPUs 0 is unknown";
        assert_eq!(topology.problems(), [expected]);
    }

    #[test]
    fn a_machine_that_does_not_tell() {
        let machine = Machine {
            last_level_cache: None,
            numa_domain: None,
            package: None,
            ..Machine::with_siblings(4)
        };
        let topology = machine.topology();
        assert_eq!(topology.problems(), NOTHING);
        assert!(topology.knows_siblings());
        assert_eq!(cores(&topology), ["0-1", "2-3"]);
        assert_eq!(caches(&topology), NOTHING);
        assert_eq!(numa_domains(&topology), NOTHING);
        assert_eq!(packages(&topology), NOTHING);
        assert_eq!(kinds(&topology), NOTHING);
        let core = Core {
            id: CoreId(CpuId(2)),
            cpus: cpus("2-3"),
            kind: None,
            last_level_cache: None,
            numa_domain: None,
            package: None,
        };
        assert_eq!(topology.cores()[1], core);
    }

    #[test]
    fn files_of_other_kernels() {
        let expected = Machine::with_siblings(4).topology();
        let files = Machine::with_siblings(4).write();
        files.remove(&format!("{CPU}/online"));
        for cpu in 0..4 {
            let dir = format!("{CPU}/cpu{cpu}/topology");
            files.remove(&format!("{dir}/core_cpus_list"));
            let siblings = ["0-1", "2-3"][cpu / 2];
            files.write(&format!("{dir}/thread_siblings_list"), siblings);
        }
        assert_eq!(files.topology(&cpus("1")), expected);

        // The last cache is the one with the highest level, whatever the order.
        for cpu in 0..4 {
            let dir = format!("{CPU}/cpu{cpu}/cache/index2");
            files.write(&format!("{dir}/level"), 2);
            files.write(&format!("{dir}/shared_cpu_list"), ["0-1", "2-3"][cpu / 2]);
        }
        assert_eq!(files.topology(&cpus("1")), expected);

        // Some versions end lists with a NUL.
        for (file, list) in [
            ("cpu/online", "0-3"),
            ("cpu/cpu0/topology/thread_siblings_list", "0-1"),
            ("cpu/cpu0/cache/index1/shared_cpu_list", "0-3"),
            ("node/node0/cpulist", "0-3"),
        ] {
            files.write(&format!("devices/system/{file}"), format!("{list}\n\0"));
        }
        assert_eq!(files.topology(&cpus("1")), expected);
    }

    /// What is wrong is unknown, and nothing else. `None` stands for a file that
    /// is missing.
    #[test]
    fn wrong_and_missing_files() {
        // Siblings are n and n + 8.
        let machine = Machine {
            core: |cpu| cpu % 8,
            numa_domain: Some(|cpu| cpu % 8 / 4),
            capacity: Some(|_| 1024),
            max_mhz: Some(|_| 3000),
            ..Machine::simple(16)
        };
        let good = machine.topology();
        assert_eq!(good.problems(), NOTHING);
        let with = |file: &str, text: Option<&str>, problem: &str| {
            let files = machine.write();
            let file = format!("devices/system/{file}");
            match text {
                Some(text) => files.write(&file, text),
                None => files.remove(&file),
            }
            let mut topology = files.topology(&cpus("0-15"));
            let problems = std::mem::take(&mut topology.problems);
            assert_eq!(problems.len(), 1, "{file}: {problems:?}");
            assert!(problems[0].contains(problem), "{file}: {problems:?}");
            assert_eq!(topology.cpus(), good.cpus());
            topology
        };

        for (text, problem) in [
            (None, "no list of the siblings of CPU 1 in"),
            (Some("?"), "core_cpus_list: '?' is not the number"),
            (Some("9"), "CPUs 1 are missing in"),
            (Some("0-1,9"), "CPUs 0 are in more than one core"),
        ] {
            let topology = with("cpu/cpu1/topology/core_cpus_list", text, problem);
            assert!(!topology.knows_siblings());
            assert_eq!(topology.cores().len(), 16);
            assert_eq!(caches(&topology), caches(&good));
            assert_eq!(numa_domains(&topology), numa_domains(&good));
            assert_eq!(
                topology.core_of(CpuId(9)).unwrap().numa_domain,
                Some(NumaDomainId(0))
            );
        }

        // Others say that this core shares their cache.
        let cache = "cpu/cpu1/cache/index1/shared_cpu_list";
        assert_eq!(with(cache, Some("x"), "shared_cpu_list: 'x' is not"), good);
        // They contradict each other.
        let topology = with(
            cache,
            Some("1,9"),
            "CPUs 1,9 are in more than one last-level",
        );
        assert_eq!(caches(&topology), NOTHING);
        assert!(topology
            .cores()
            .iter()
            .all(|core| core.last_level_cache.is_none()));
        assert_eq!(cores(&topology), cores(&good));

        // Broken firmware.
        let topology = with(
            "node/node1/cpulist",
            Some("3-7,11-15"),
            "CPUs 3,11 are in more",
        );
        assert_eq!(numa_domains(&topology), NOTHING);
        assert!(topology
            .cores()
            .iter()
            .all(|core| core.numa_domain.is_none()));
        assert_eq!(caches(&topology), caches(&good));
        // A domain that is offline takes nothing from the other one.
        let topology = with(
            "node/node1",
            None,
            "the NUMA domain of CPUs 4-7,12-15 is unknown",
        );
        assert_eq!(numa_domains(&topology), ["0-3,8-11"]);
        assert_eq!(topology.cores()[0].numa_domain, Some(NumaDomainId(0)));
        assert_eq!(topology.cores()[4].numa_domain, None);
        // Half of a core is not enough.
        let topology = with(
            "node/node0/cpulist",
            Some("0-3,8,10-11"),
            "the NUMA domain of CPUs 1,9 is unknown",
        );
        assert_eq!(topology.cores()[0].numa_domain, Some(NumaDomainId(0)));
        assert_eq!(topology.cores()[1].numa_domain, None);

        let package = "cpu/cpu1/topology/physical_package_id";
        with(package, Some("x"), "physical_package_id: invalid digit");
        let topology = with(package, Some("-1"), "the package of CPUs 1,9 is unknown");
        assert_eq!(packages(&topology), ["0,2-8,10-15"]);
        assert_eq!(topology.cores()[1].package, None);

        // Speeds can only be compared if all are known.
        let topology = with(
            "cpu/cpu1/cpu_capacity",
            None,
            "the capacity of CPUs 1,9 is unknown",
        );
        let kind = &topology.core_kinds()[0];
        assert_eq!((kind.capacity, kind.max_mhz), (None, Some(3000)));
        let frequency = "cpu/cpu1/cpufreq/cpuinfo_max_freq";
        let topology = with(
            frequency,
            None,
            "the maximum frequency of CPUs 1,9 is unknown",
        );
        let kind = &topology.core_kinds()[0];
        assert_eq!((kind.capacity, kind.max_mhz), (Some(1024), None));

        assert_eq!(with("cpu/online", Some("x"), "online: 'x' is not"), good);
    }

    #[test]
    fn the_same_problem_with_many_cpus_is_reported_once() {
        // Siblings that claim to have an L3 cache each, as in some virtual
        // machines.
        let machine = Machine {
            last_level_cache: Some(|cpu| (3, cpu)),
            ..Machine::with_siblings(40)
        };
        let files = machine.write();
        for cpu in 0..40 {
            files.write(&format!("{CPU}/cpu{cpu}/cpu_capacity"), "fast");
        }
        let topology = files.topology(&cpus("0-39"));
        assert_eq!(topology.cores().len(), 20);
        assert_eq!(caches(&topology), NOTHING);
        assert_eq!(kinds(&topology), NOTHING);
        let problems = topology.problems();
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(
            problems[0].contains("CPUs 1 are missing in"),
            "{problems:?}"
        );
        assert!(
            problems[1].contains("cpu0/cpu_capacity: invalid"),
            "{problems:?}"
        );
    }

    #[test]
    fn without_any_files_only_the_usable_cpus_are_known() {
        let topology = topology_at(Path::new("/nonexistent"), &cpus("3,5"));
        assert_eq!(topology.cpus().to_string(), "3,5");
        assert_eq!(cores(&topology), ["3", "5"]);
        assert!(!topology.knows_siblings());
        assert_eq!(topology.problems().len(), 1);
    }

    #[test]
    fn this_machine_has_all_cpus_that_we_may_use() {
        let topology = Topology::detect();
        let usable = crate::affinity(crate::Thread::Current).unwrap();
        assert!(usable.is_subset(topology.cpus()));
    }
}
