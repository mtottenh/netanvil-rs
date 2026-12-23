//! What Linux says about the hardware.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::{parse_cpu_list, CoreId, Cpu, CpuId, CpuSet, NumaNodeId, PackageId, Topology, L3};

/// Any problem, in words for people.
type Fact<T> = Result<T, String>;

/// A directory like `/sys/devices/system`, which is the default. It describes
/// the whole machine, even inside a container.
#[derive(Debug, Clone)]
pub struct Sysfs {
    root: PathBuf,
}

impl Default for Sysfs {
    fn default() -> Self {
        Self::at("/sys/devices/system")
    }
}

impl Sysfs {
    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// All CPUs of the machine that are switched on.
    pub fn online_cpus(&self) -> std::io::Result<CpuSet> {
        let cpus = parse_cpu_list(&read(&self.root.join("cpu/online"))?);
        let cpus = cpus.map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        Ok(cpus.into_iter().collect())
    }

    /// What is known about these CPUs. Those that are offline are left out.
    pub fn topology(&self, cpus: &CpuSet) -> Topology {
        let mut ids: Vec<_> = cpus.iter().collect();
        let mut problems = Vec::new();
        match self.online_cpus() {
            Ok(online) if ids.iter().any(|&cpu| online.contains(cpu)) => {
                ids.retain(|&cpu| online.contains(cpu));
            }
            Ok(online) => problems.push(format!("only CPUs {online} are online, not {cpus}")),
            // The files of the CPUs tell enough.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => problems.push(format!("cannot read which CPUs are online: {e}")),
        }

        let mut all: Vec<_> = ids
            .into_iter()
            .map(|id| Cpu {
                id,
                core: None,
                l3: L3::Unknown,
                node: None,
                package: None,
            })
            .collect();
        // Cores first: the others are checked against them.
        let threads = self.add_cores(&mut all).unwrap_or_else(|problem| {
            problems.push(problem);
            BTreeMap::new()
        });
        problems.extend(add(&mut all, |cpu| self.l3(cpu), |cpu| &mut cpu.l3).err());
        match self.nodes() {
            Ok(None) => {}
            Ok(Some(nodes)) => {
                let node = |cpu| Ok(nodes.get(&cpu).copied());
                problems.extend(add(&mut all, node, |cpu| &mut cpu.node).err());
                let ids = all.iter().map(|cpu| cpu.id);
                let lost: CpuSet = ids.filter(|cpu| !nodes.contains_key(cpu)).collect();
                if !lost.is_empty() {
                    problems.push(format!("no memory node has CPUs {lost}"));
                }
            }
            Err(problem) => problems.push(problem),
        }
        problems.extend(add(&mut all, |cpu| self.package(cpu), |cpu| &mut cpu.package).err());
        Topology::new(all, threads, problems)
    }

    fn cpu_dir(&self, cpu: CpuId) -> PathBuf {
        self.root.join(format!("cpu/cpu{cpu}"))
    }

    /// Returns the threads of each core, whether we asked for them or not.
    fn add_cores(&self, cpus: &mut [Cpu]) -> Fact<BTreeMap<CoreId, CpuSet>> {
        let mut threads_of = BTreeMap::new();
        let mut cores = Vec::new();
        for &Cpu { id, .. } in cpus.iter() {
            let threads = self.threads_of_core(id)?;
            let core = CoreId(threads[0]);
            if *threads_of.entry(core).or_insert_with(|| threads.clone()) != threads {
                return Err(format!(
                    "the threads of the core of CPU {id} contradict others"
                ));
            }
            cores.push(core);
        }
        for (cpu, core) in cpus.iter_mut().zip(cores) {
            cpu.core = Some(core);
        }
        let sets = threads_of
            .into_iter()
            .map(|(core, threads)| (core, threads.into_iter().collect()));
        Ok(sets.collect())
    }

    fn threads_of_core(&self, cpu: CpuId) -> Fact<Vec<CpuId>> {
        let dir = self.cpu_dir(cpu).join("topology");
        // The second name is that of kernels before 5.3.
        for name in ["core_cpus_list", "thread_siblings_list"] {
            if let Some(threads) = read_list_with(&dir.join(name), cpu)? {
                return Ok(threads);
            }
        }
        Err(format!(
            "no list of the threads of its core for CPU {cpu} in {}",
            dir.display()
        ))
    }

    fn l3(&self, cpu: CpuId) -> Fact<L3> {
        let mut known = L3::Unknown;
        for index in 0.. {
            let cache = self.cpu_dir(cpu).join(format!("cache/index{index}"));
            match read_if_exists(&cache.join("level"))?.as_deref() {
                Some("3") => {
                    let sharing = read_list_with(&cache.join("shared_cpu_list"), cpu)?;
                    return Ok(sharing.map_or(L3::Unknown, |cpus| L3::SharedFrom(cpus[0])));
                }
                Some(_) => known = L3::Absent,
                None => break,
            }
        }
        Ok(known)
    }

    fn package(&self, cpu: CpuId) -> Fact<Option<PackageId>> {
        let path = self.cpu_dir(cpu).join("topology/physical_package_id");
        match read_if_exists(&path)?.as_deref() {
            // Some firmware does not tell.
            None | Some("-1") => Ok(None),
            Some(id) => match id.parse() {
                Ok(id) => Ok(Some(PackageId(id))),
                Err(e) => Err(format!("{}: {e}", path.display())),
            },
        }
    }

    /// The memory node of each CPU. Those of a node that is offline have none.
    /// `None` if the kernel does not know about nodes.
    fn nodes(&self) -> Fact<Option<BTreeMap<CpuId, NumaNodeId>>> {
        let Ok(entries) = fs::read_dir(self.root.join("node")) else {
            return Ok(None);
        };
        let number = |entry: fs::DirEntry| -> Option<usize> {
            let name = entry.file_name();
            name.to_str()?.strip_prefix("node")?.parse().ok()
        };
        let mut numbers: Vec<_> = entries.flatten().filter_map(number).collect();
        numbers.sort_unstable();
        let mut nodes = BTreeMap::new();
        for number in numbers {
            let path = self.root.join(format!("node/node{number}/cpulist"));
            // Nodes that only have memory have an empty list.
            for cpu in read_list(&path)?.unwrap_or_default() {
                if let Some(other) = nodes.insert(cpu, NumaNodeId(number)) {
                    // The firmware of some machines is that broken.
                    return Err(format!("CPU {cpu} is in memory nodes {other} and {number}"));
                }
            }
        }
        Ok(Some(nodes))
    }
}

/// Find out something about all CPUs. Changes none if that fails for one, or if
/// it is not the same for all threads of a core.
fn add<T: Copy + PartialEq>(
    cpus: &mut [Cpu],
    get: impl Fn(CpuId) -> Fact<T>,
    field: fn(&mut Cpu) -> &mut T,
) -> Fact<()> {
    let mut of_core = BTreeMap::new();
    let mut facts = Vec::new();
    for cpu in cpus.iter() {
        let fact = get(cpu.id)?;
        if let Some(core) = cpu.core {
            if *of_core.entry(core).or_insert(fact) != fact {
                return Err(format!(
                    "threads of one core do not share its cache, node and socket: CPU {} differs",
                    cpu.id
                ));
            }
        }
        facts.push(fact);
    }
    for (cpu, fact) in cpus.iter_mut().zip(facts) {
        *field(cpu) = fact;
    }
    Ok(())
}

/// Without the end of the line. Some kernels add a NUL to it.
fn read(path: &Path) -> std::io::Result<String> {
    let text = fs::read_to_string(path)?;
    let end = |c: char| c.is_whitespace() || c == '\0';
    Ok(text.trim_matches(end).to_string())
}

fn read_if_exists(path: &Path) -> Fact<Option<String>> {
    match read(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

/// In ascending order.
fn read_list(path: &Path) -> Fact<Option<Vec<CpuId>>> {
    let Some(text) = read_if_exists(path)? else {
        return Ok(None);
    };
    let mut cpus = parse_cpu_list(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    cpus.sort_unstable();
    Ok(Some(cpus))
}

/// A list that must contain this CPU.
fn read_list_with(path: &Path, cpu: CpuId) -> Fact<Option<Vec<CpuId>>> {
    let cpus = read_list(path)?;
    if cpus.as_ref().is_some_and(|cpus| !cpus.contains(&cpu)) {
        return Err(format!("CPU {cpu} is missing in {}", path.display()));
    }
    Ok(cpus)
}
