//! What the CPUs and threads of this machine do, as the kernel counts it.
//!
//! These are facts from the files in `/proc`, and nobody has to do anything for
//! them: looking at a thread costs that thread nothing. All of them are totals, so
//! what happened in a while is the difference between two of them. Other systems
//! than Linux do not have these files, and nothing is known there.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::{CpuId, CpuSet};

/// Where to find the files of the kernel.
#[derive(Debug, Clone)]
pub struct Kernel {
    root: PathBuf,
    /// In what unit it counts CPU time.
    tick: Duration,
}

/// A thread of this process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadName {
    /// The ID of the kernel, as in [`Thread::Id`](crate::Thread::Id).
    pub id: i32,
    /// The first 15 bytes of its name.
    pub name: String,
    /// A greater one started later.
    pub started: u64,
    /// The CPU that it ran on last.
    pub cpu: CpuId,
}

/// How a thread has spent its time. The rest of it, it had nothing to do.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ThreadTimes {
    /// It had a CPU.
    pub ran: Duration,
    /// It was ready to run, but something else had its CPU.
    pub waited: Duration,
}

/// How a CPU has spent its time. What is in none of these, it ran threads.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CpuTimes {
    pub idle: Duration,
    /// Handling interrupts of devices, such as packets that arrive.
    pub interrupts: Duration,
    /// The hypervisor gave it to somebody else.
    pub stolen: Duration,
}

impl Default for Kernel {
    fn default() -> Self {
        Self::at("/proc")
    }
}

impl Kernel {
    /// With a copy of `/proc`.
    pub fn at(root: impl Into<PathBuf>) -> Self {
        // SAFETY: the call only returns a number.
        let per_sec = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        Self {
            root: root.into(),
            tick: Duration::from_secs(1) / u32::try_from(per_sec).unwrap_or(100).max(1),
        }
    }

    /// The threads of this process.
    pub fn own_threads(&self) -> io::Result<Vec<ThreadName>> {
        let tasks = self.root.join("self/task");
        let mut text = String::new();
        let ids = numbers_in(&tasks)?;
        // One that has ended meanwhile is not interesting.
        let threads = ids.filter_map(|id| {
            let stat = Stat::read(&tasks.join(id.to_string()), &mut text)?;
            Some(ThreadName {
                id,
                name: stat.name,
                started: stat.started,
                cpu: stat.cpu,
            })
        });
        Ok(threads.collect())
    }

    /// The times of a thread of this process. An error if it has ended, or if the
    /// kernel does not count them.
    pub fn thread_times(&self, id: i32) -> io::Result<ThreadTimes> {
        let path = self.root.join(format!("self/task/{id}/schedstat"));
        let text = std::fs::read_to_string(path)?;
        let mut numbers = text.split_ascii_whitespace().map(str::parse::<u64>);
        match (numbers.next(), numbers.next(), numbers.next()) {
            // It is all zeros if it is switched off, but every thread has run.
            (Some(Ok(ran)), Some(Ok(waited)), Some(Ok(turns))) if turns > 0 => Ok(ThreadTimes {
                ran: Duration::from_nanos(ran),
                waited: Duration::from_nanos(waited),
            }),
            _ => Err(io::ErrorKind::Unsupported.into()),
        }
    }

    /// The CPUs that a thread of this process may use, as [`affinity`](crate::affinity)
    /// says for this machine.
    pub fn allowed_cpus(&self, id: i32) -> io::Result<CpuSet> {
        let path = self.root.join(format!("self/task/{id}/status"));
        let text = std::fs::read_to_string(path)?;
        let mut lines = text.lines();
        let list = lines.find_map(|line| line.strip_prefix("Cpus_allowed_list:"));
        let cpus = list.and_then(|list| list.trim().parse().ok());
        cpus.ok_or_else(|| io::ErrorKind::InvalidData.into())
    }

    /// The times of every CPU that is online.
    pub fn cpu_times(&self) -> io::Result<BTreeMap<CpuId, CpuTimes>> {
        let text = std::fs::read_to_string(self.root.join("stat"))?;
        let times = text.lines().filter_map(|line| {
            let mut words = line.split_ascii_whitespace();
            let cpu = words.next()?.strip_prefix("cpu")?.parse().ok()?;
            let ticks: Vec<u64> = words.map_while(|word| word.parse().ok()).collect();
            // user nice system idle iowait irq softirq steal
            let [_, _, _, idle, iowait, irq, softirq, steal, ..] = ticks[..] else {
                return None;
            };
            let times = CpuTimes {
                idle: self.time(idle) + self.time(iowait),
                interrupts: self.time(irq) + self.time(softirq),
                stolen: self.time(steal),
            };
            Some((CpuId(cpu), times))
        });
        Ok(times.collect())
    }

    /// To find out which programs run on which CPUs.
    pub fn programs(&self) -> Programs {
        Programs {
            kernel: self.clone(),
            processes: HashMap::new(),
            looked: None,
        }
    }
}

/// CPU time that a thread of any program has used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Use {
    pub process: i32,
    pub thread: i32,
    /// The first 15 bytes of their names. Whoever starts a program can choose them.
    pub program: String,
    pub thread_name: String,
    /// The one that it ran on last. It can have used others, too.
    pub cpu: CpuId,
    pub time: Duration,
}

/// What ran in a while.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Uses {
    pub length: Duration,
    pub uses: Vec<Use>,
}

/// Finds out which threads of this machine use its CPUs. In a container, these are
/// only those of the container.
///
/// This reads a file for each process, and one for each thread of those that ran.
/// That takes a few milliseconds.
#[derive(Debug)]
pub struct Programs {
    kernel: Kernel,
    processes: HashMap<i32, Process>,
    looked: Option<Instant>,
}

#[derive(Debug, Default)]
struct Process {
    started: u64,
    ticks: u64,
    /// When each thread has started, and its time. `None` = not looked at yet.
    threads: Option<HashMap<i32, (u64, u64)>>,
}

impl Programs {
    /// Everything that ran since the last call. `None` the first time.
    ///
    /// The threads of a process are looked at when it runs. If it has many, they
    /// are missing in the first answer after that.
    pub fn since_last(&mut self) -> io::Result<Option<Uses>> {
        self.since_last_at(Instant::now())
    }

    /// The same, if it is known what time it is.
    pub fn since_last_at(&mut self, now: Instant) -> io::Result<Option<Uses>> {
        let is_first = self.looked.is_none();
        let ids = numbers_in(&self.kernel.root)?;
        let mut known = std::mem::take(&mut self.processes);
        let mut uses = Vec::new();
        let mut text = String::new();
        for id in ids {
            let files = self.kernel.root.join(id.to_string());
            let Some(stat) = Stat::read(&files, &mut text) else {
                continue;
            };
            let known = known.remove(&id);
            // The IDs are used again.
            let known = known.filter(|process| process.started == stat.started);
            // One that nobody has seen has started since.
            let is_new = known.is_none() && !is_first;
            let mut process = known.unwrap_or(Process {
                started: stat.started,
                ticks: if is_new { 0 } else { stat.ticks },
                threads: is_new.then(HashMap::new),
            });
            let ticks = stat.ticks.saturating_sub(process.ticks);
            process.ticks = stat.ticks;
            if ticks > 0 && stat.threads == 1 {
                uses.push(Use {
                    process: id,
                    thread: id,
                    program: stat.name.clone(),
                    thread_name: stat.name,
                    cpu: stat.cpu,
                    time: self.kernel.time(ticks),
                });
            } else if ticks > 0 {
                let threads = self.kernel.threads(&files, &mut text);
                if let Some(before) = &process.threads {
                    uses.extend(threads.iter().filter_map(|(thread, now)| {
                        let before = before
                            .get(thread)
                            .filter(|(start, _)| *start == now.started);
                        let ticks = now
                            .ticks
                            .checked_sub(before.map_or(0, |(_, ticks)| *ticks))?;
                        (ticks > 0).then(|| Use {
                            process: id,
                            thread: *thread,
                            program: stat.name.clone(),
                            thread_name: now.name.clone(),
                            cpu: now.cpu,
                            time: self.kernel.time(ticks),
                        })
                    }));
                }
                let seen = threads
                    .into_iter()
                    .map(|(id, t)| (id, (t.started, t.ticks)));
                process.threads = Some(seen.collect());
            }
            self.processes.insert(id, process);
        }
        let last = self.looked.replace(now);
        Ok(last.map(|last| Uses {
            length: now.saturating_duration_since(last),
            uses,
        }))
    }
}

impl Kernel {
    fn time(&self, ticks: u64) -> Duration {
        // 32 bits of them are over after 497 days.
        let tick = self.tick.as_nanos() as u64;
        Duration::from_nanos(tick.saturating_mul(ticks))
    }

    fn threads(&self, process: &Path, text: &mut String) -> Vec<(i32, Stat)> {
        let tasks = process.join("task");
        let Ok(ids) = numbers_in(&tasks) else {
            return Vec::new();
        };
        ids.filter_map(|id| Some((id, Stat::read(&tasks.join(id.to_string()), text)?)))
            .collect()
    }
}

/// What the file `stat` of a process or thread says.
struct Stat {
    name: String,
    /// CPU time.
    ticks: u64,
    threads: u64,
    started: u64,
    cpu: CpuId,
}

impl Stat {
    fn read(files: &Path, text: &mut String) -> Option<Self> {
        let mut bytes = std::mem::take(text).into_bytes();
        bytes.clear();
        let read = File::open(files.join("stat")).and_then(|mut f| f.read_to_end(&mut bytes));
        // A name can be anything, also half a character.
        *text = match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
        };
        read.ok().and_then(|_| Self::parse(text))
    }

    fn parse(text: &str) -> Option<Self> {
        // The name can contain spaces and parentheses.
        let (start, rest) = text.rsplit_once(')')?;
        let name = start.split_once('(')?.1.into();
        let rest: Vec<&str> = rest.split_ascii_whitespace().collect();
        // As numbered in proc(5), where the name is the second.
        let field = |number: usize| rest.get(number - 3)?.parse::<u64>().ok();
        Some(Self {
            name,
            ticks: field(14)? + field(15)?,
            threads: field(20)?,
            started: field(22)?,
            cpu: CpuId(field(39)? as usize),
        })
    }
}

fn numbers_in(directory: &Path) -> io::Result<impl Iterator<Item = i32>> {
    let entries = std::fs::read_dir(directory)?;
    Ok(entries.filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::TryRecvError;

    /// A `/proc` of our own.
    struct Files(tempfile::TempDir);

    impl Files {
        fn new() -> Self {
            Self(tempfile::tempdir().unwrap())
        }

        fn write(&self, path: &str, text: impl AsRef<[u8]>) {
            let path = self.0.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        /// Process or thread with `ticks` of CPU time in two parts.
        fn stat(&self, path: &str, name: &str, ticks: u64, threads: u64, started: u64, cpu: usize) {
            let (user, system) = (ticks - ticks / 3, ticks / 3);
            let text = format!(
                "7 ({name}) S 1 1 1 0 -1 0 0 0 0 0 {user} {system} 99 99 20 0 {threads} 0 \
                 {started} 1 1 1 1 1 1 1 1 0 0 0 0 0 0 0 17 {cpu} 0 0 0 0 0"
            );
            self.write(&format!("{path}/stat"), text);
        }

        fn kernel(&self) -> Kernel {
            Kernel {
                root: self.0.path().into(),
                tick: Duration::from_millis(10),
            }
        }
    }

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    #[test]
    fn the_times_of_a_cpu_are_told_apart() {
        let files = Files::new();
        files.write(
            "stat",
            "cpu  1 2 3 4 5 6 7 8 0 0\n\
             cpu0 100 1 50 700 20 3 40 9 0 0\n\
             cpu12 1 0 1 5 0 0 0 0\n\
             cpu13 1 0\n\
             cpu14 0 0 0 4302720000 0 0 0 0\n\
             intr 1 2 3\nctxt 9\n",
        );
        let times = files.kernel().cpu_times().unwrap();
        let first = CpuTimes {
            idle: ms(7200),
            interrupts: ms(430),
            stolen: ms(90),
        };
        let other = CpuTimes {
            idle: ms(50),
            ..Default::default()
        };
        // One that had nothing to do for more than 2^32 ticks.
        let idle = CpuTimes {
            idle: Duration::from_secs(498 * 24 * 3600),
            ..Default::default()
        };
        let expected = [(CpuId(0), first), (CpuId(12), other), (CpuId(14), idle)];
        assert_eq!(times, expected.into());
    }

    #[test]
    fn a_thread_that_was_not_counted_is_unknown() {
        let files = Files::new();
        files.write("self/task/12/schedstat", "5000000 7000000 3\n");
        files.write("self/task/13/schedstat", "0 0 0\n");
        files.write("self/task/14/schedstat", "hello\n");
        let kernel = files.kernel();
        let known = ThreadTimes {
            ran: ms(5),
            waited: ms(7),
        };
        assert_eq!(kernel.thread_times(12).unwrap(), known);
        for id in [13, 14, 15] {
            assert!(kernel.thread_times(id).is_err(), "{id}");
        }
    }

    #[test]
    fn a_thread_may_use_what_the_kernel_lists() {
        let files = Files::new();
        let status = "Name:\tx\nCpus_allowed:\t0f1\nCpus_allowed_list:\t0,4-7\nMems_allowed:\t1\n";
        files.write("self/task/12/status", status);
        files.write("self/task/13/status", "Name:\tx\n");
        let kernel = files.kernel();
        let cpus = kernel.allowed_cpus(12).unwrap();
        assert_eq!(cpus.to_string(), "0,4-7");
        assert!(kernel.allowed_cpus(13).is_err() && kernel.allowed_cpus(14).is_err());
    }

    #[test]
    fn a_name_can_be_anything() {
        let files = Files::new();
        files.stat("self/task/12", "a) R (b 1 2", 10, 1, 77, 3);
        files.write("self/task/13/stat", b"13 (\xffx) S 1 2".as_slice());
        files.write("self/task/14/stat", b"".as_slice());
        let threads = files.kernel().own_threads().unwrap();
        let only = ThreadName {
            id: 12,
            name: "a) R (b 1 2".into(),
            started: 77,
            cpu: CpuId(3),
        };
        assert_eq!(threads, [only]);
        let odd = b"13 (\xff) S 1 1 1 0 -1 0 0 0 0 0 1 0 9 9 20 0 1 0 5 1 1 1 1 1 1 1 1 0 0 0 0 0 0 0 17 2";
        files.write("self/task/13/stat", odd);
        let names = files.kernel().own_threads().unwrap();
        assert!(names.iter().any(|thread| thread.name == "\u{fffd}"));
    }

    /// Program, thread, CPU and milliseconds of everything that ran.
    fn ran(programs: &mut Programs) -> Option<Vec<(String, String, usize, u128)>> {
        let uses = programs.since_last().unwrap()?.uses;
        let mut uses: Vec<_> = uses
            .into_iter()
            .map(|u| (u.program, u.thread_name, u.cpu.0, u.time.as_millis()))
            .collect();
        uses.sort();
        Some(uses)
    }

    fn one(program: &str, thread: &str, cpu: usize, ms: u128) -> (String, String, usize, u128) {
        (program.into(), thread.into(), cpu, ms)
    }

    #[test]
    fn programs_are_known_by_what_they_used_since_the_last_time() {
        let files = Files::new();
        files.write("not-a-process/stat", "x");
        files.stat("10", "idle", 500, 1, 1, 0);
        files.stat("11", "burn", 500, 1, 1, 2);
        files.stat("12", "server", 100, 2, 1, 0);
        files.stat("12/task/12", "server", 40, 2, 1, 0);
        files.stat("12/task/13", "helper", 60, 2, 1, 3);
        let mut programs = files.kernel().programs();
        assert_eq!(ran(&mut programs), None);
        assert_eq!(ran(&mut programs), Some(vec![]));

        files.stat("11", "burn", 560, 1, 1, 2);
        files.stat("12", "server", 110, 2, 1, 0);
        // Its threads are looked at for the first time.
        assert_eq!(ran(&mut programs), Some(vec![one("burn", "burn", 2, 600)]));
        files.stat("12", "server", 130, 3, 1, 0);
        files.stat("12/task/13", "helper", 75, 3, 1, 3);
        files.stat("12/task/14", "new", 5, 3, 9, 1);
        let helpers = [one("server", "helper", 3, 150), one("server", "new", 1, 50)];
        assert_eq!(ran(&mut programs), Some(helpers.into()));

        // Somebody else has got the ID, and another one has started.
        files.stat("11", "young", 7, 1, 50, 1);
        files.stat("15", "many", 9, 2, 60, 1);
        files.stat("15/task/15", "many", 2, 2, 60, 1);
        files.stat("15/task/16", "more", 7, 2, 60, 0);
        std::fs::remove_dir_all(files.0.path().join("10")).unwrap();
        let young = [
            one("many", "many", 1, 20),
            one("many", "more", 0, 70),
            one("young", "young", 1, 70),
        ];
        assert_eq!(ran(&mut programs), Some(young.into()));
        assert_eq!(ran(&mut programs), Some(vec![]));
    }

    #[test]
    fn without_the_files_nothing_is_known() {
        let kernel = Kernel::at("/nowhere");
        assert!(kernel.own_threads().is_err());
        assert!(kernel.cpu_times().is_err());
        assert!(kernel.programs().since_last().is_err());
    }

    /// With the files of this machine.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_thread_that_computes_is_found_by_its_name() {
        let kernel = Kernel::default();
        let mut programs = kernel.programs();
        assert_eq!(programs.since_last().unwrap(), None);
        programs.since_last().unwrap();
        // It ends when this side is dropped, also by a failure.
        let (tell, wait) = std::sync::mpsc::channel::<()>();
        let compute = move || while wait.try_recv() == Err(TryRecvError::Empty) {};
        let busy = std::thread::Builder::new().name("usage-test-busy".into());
        let thread = busy.spawn(compute).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        let is_ours = |u: &&Use| u.thread_name == "usage-test-busy";
        let used = loop {
            assert!(Instant::now() < deadline);
            std::thread::sleep(ms(50));
            let uses = programs.since_last().unwrap().unwrap().uses;
            if let Some(used) = uses.iter().find(is_ours) {
                break used.clone();
            }
        };
        assert_eq!(used.process, std::process::id() as i32);
        let threads = kernel.own_threads().unwrap();
        let known = threads.iter().find(|t| t.id == used.thread).unwrap();
        assert_eq!(known.name, "usage-test-busy");
        assert!(kernel.cpu_times().unwrap().contains_key(&known.cpu));
        let allowed = crate::affinity(crate::Thread::Id(known.id)).unwrap();
        assert_eq!(kernel.allowed_cpus(known.id).unwrap(), allowed);
        if let Ok(times) = kernel.thread_times(known.id) {
            assert!(times.ran >= used.time, "{times:?} {used:?}");
        }
        drop(tell);
        thread.join().unwrap();
    }
}
