//! What the threads of a test do, for whoever looks for the one that is in trouble.
//!
//! The engine knows what became of the requests of each worker, and the kernel what
//! else ran on their CPUs. [`Threads`] puts both together and says why a thread is
//! late. The engine tells its part in the thread that controls the test, which must
//! not wait, so it only leaves an [`Interval`] there.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use netanvil_core::placement::CoreLayout;
use netanvil_core::{is_late, Stretch, WorkerWindow, WorkersUpdate};
use netanvil_proto::watch::{
    rounded, By, Cause, Delays, Failed, Figures, InFlight, Kind, Needs, Others, Role, Sibling,
    Thread, Time, User,
};
use netanvil_topology::usage::{CpuTimes, Kernel, Programs, ThreadTimes, Use, Uses};
use netanvil_topology::{affinity, set_affinity, CpuId, CpuSet, Topology};

/// What the engine says about its workers, see [`WorkersUpdate`].
#[derive(Debug, Clone)]
pub struct Interval {
    /// Whether nothing was sent before.
    pub is_first: bool,
    pub time: Stretch,
    pub reported: Stretch,
    pub handed_out: u64,
    pub missed: u64,
    pub workers: Vec<WorkerWindow>,
    pub silent: Vec<Option<Duration>>,
}

impl From<&WorkersUpdate<'_>> for Interval {
    fn from(update: &WorkersUpdate) -> Self {
        Self {
            is_first: update.is_first,
            time: update.time,
            reported: update.reported,
            handed_out: update.handed_out,
            missed: update.missed(),
            workers: update.workers.to_vec(),
            silent: update.silent.to_vec(),
        }
    }
}

impl Interval {
    /// The time that the reports of the workers are about, on average. That is also right
    /// if some worker has not reported for a while.
    pub fn covered(&self) -> Duration {
        let reports = self.workers.iter().map(|worker| worker.worker_ns);
        let reports: Vec<_> = reports.filter(|ns| *ns > 0).collect();
        match reports.len() as u64 {
            0 => self.time.length,
            count => Duration::from_nanos(reports.iter().sum::<u64>() / count),
        }
    }

    /// Add what happened after this.
    pub fn merge(&mut self, later: Self) {
        self.time += later.time;
        self.reported += later.reported;
        self.handed_out += later.handed_out;
        self.missed += later.missed;
        for (worker, later) in self.workers.iter_mut().zip(&later.workers) {
            worker.merge(later);
        }
        self.silent = later.silent;
    }
}

/// Keep a thread that looks at a test off the CPUs where every microsecond counts. `None`
/// is the one that calls this.
pub fn keep_off(thread: Option<i32>, layout: &CoreLayout) {
    use netanvil_topology::Thread;
    let thread = thread.map_or(Thread::Current, Thread::Id);
    let Ok(allowed) = affinity(thread) else {
        return;
    };
    let busy = layout.workers.iter().copied().chain([layout.timer]);
    let busy: CpuSet = busy.flatten().collect();
    let free: CpuSet = match layout.coordinator {
        Some(cpu) => [cpu].into_iter().collect(),
        None => allowed.iter().filter(|cpu| !busy.contains(*cpu)).collect(),
    };
    // It has the lowest priority in any case.
    if !free.is_empty() {
        let _ = set_affinity(thread, &free);
    }
}

/// Follows the threads of a test in this process.
///
/// Nothing in here is for the threads of a test: it reads files, which takes a
/// millisecond or a few.
pub struct Threads {
    kernel: Kernel,
    topology: Topology,
    programs: Programs,
    /// How often this process was stopped because it had used up the CPU time that it
    /// may use.
    throttled: Box<dyn Fn() -> Option<u64> + Send>,
    /// This process.
    process: i32,
    ids: BTreeMap<Role, i32>,
    before: Option<Before>,
    needs: Needs,
    /// What each worker had in flight at the last look.
    in_flight: Vec<Option<InFlight>>,
}

/// The totals at the last look.
struct Before {
    at: Instant,
    cpus: BTreeMap<CpuId, CpuTimes>,
    threads: BTreeMap<Role, ThreadTimes>,
    throttled: Option<u64>,
    /// Whether the programs were looked at, too.
    has_programs: bool,
}

/// A part of the time below which the numbers of the kernel say nothing: it counts
/// in hundredths of a second.
const NOISE: f64 = 0.02;
/// A thread that has to wait for its CPU for this part of the time is late because
/// of that.
const WAITS: f64 = 0.05;
/// A CPU that is so busy has no time left.
const FULL: f64 = 0.95;
/// Interrupts that take that much of the time of a CPU come first, whatever else is
/// wrong.
const MUCH: f64 = 0.25;
/// If what others took is less than this part of what a thread lacks, it would gain
/// little without them.
const LITTLE: f64 = 1.0 / 3.0;
/// Less than that is not worth a name.
const LEAST: f64 = 0.005;
/// The names of threads are cut after 15 bytes, so with more workers than this, some
/// have the same.
const MAX_WORKERS: usize = 1_000;

impl Threads {
    /// `needs` is what a request of the test has to itself. `throttled` tells how often this process was
    /// stopped so far because it had used up the CPU time that it may use, if there is such
    /// a limit.
    pub fn new(needs: Needs, throttled: impl Fn() -> Option<u64> + Send + 'static) -> Self {
        Self {
            needs,
            ..Self::on(Kernel::default(), Topology::detect(), throttled)
        }
    }

    fn on(
        kernel: Kernel,
        topology: Topology,
        throttled: impl Fn() -> Option<u64> + Send + 'static,
    ) -> Self {
        Self {
            programs: kernel.programs(),
            kernel,
            topology,
            throttled: Box::new(throttled),
            process: std::process::id() as i32,
            ids: BTreeMap::new(),
            before: None,
            needs: Needs::default(),
            in_flight: Vec::new(),
        }
    }

    /// The next interval begins now. The threads should be there already.
    pub fn begin(&mut self) {
        self.begin_at(Instant::now);
    }

    fn begin_at(&mut self, clock: impl Fn() -> Instant) {
        // So that there is something to compare with.
        let _ = self.programs.since_last_at(clock());
        // There can be more threads than are known.
        let totals = self.totals(&clock, self.ids.len());
        self.before = Some(Before {
            has_programs: true,
            ..totals
        });
        self.in_flight.clear();
    }

    /// What each thread did in this `interval`, which has just ended and has begun
    /// at the last call: the timer thread, then the workers in their order. The first
    /// call does not know much, if there was no [`begin`](Self::begin). Who else uses
    /// the CPU of a thread is only looked up if that is a lot, or if somebody looks
    /// `closely`.
    pub fn look(&mut self, interval: &Interval, closely: bool) -> Vec<Thread> {
        self.look_at(Instant::now, interval, closely)
    }

    fn totals(&mut self, clock: impl Fn() -> Instant, workers: usize) -> Before {
        self.find(workers);
        let cpus = self.kernel.cpu_times().unwrap_or_default();
        // Between the times of the CPUs and of the threads, which are compared with
        // the time between two such stamps. On a busy machine, this thread can have
        // to wait for a CPU for a long time before it gets here, or after it.
        let at = clock();
        Before {
            at,
            cpus,
            threads: self.times(),
            throttled: (self.throttled)(),
            has_programs: false,
        }
    }

    fn look_at(
        &mut self,
        clock: impl Fn() -> Instant,
        interval: &Interval,
        closely: bool,
    ) -> Vec<Thread> {
        let workers = interval.workers.len();
        let at_first = interval.is_first.then(InFlight::default);
        self.in_flight.resize(workers, at_first);
        let totals = self.totals(&clock, workers);
        let before = self.before.replace(totals);
        let after = self.before.as_ref().expect("it has just been set");
        let roles = (0..workers).map(|worker| Role::Worker(worker as u16));
        let roles = std::iter::once(Role::Timer).chain(roles);
        let mut threads: Vec<_> = roles
            .map(|role| {
                let id = self.ids.get(&role);
                let cpus = id.and_then(|id| self.kernel.allowed_cpus(*id).ok());
                let seen = before.as_ref().and_then(|before| {
                    let cpus = cpus.as_ref()?;
                    let ran = Difference::new(before, after).thread(role, cpus, &self.topology)?;
                    Some(ran)
                });
                (role, cpus, seen)
            })
            .collect();
        let was_throttled = before.as_ref().is_some_and(|before| {
            let counts = before.throttled.zip(after.throttled);
            counts.is_some_and(|(before, after)| after > before)
        });

        let seen = |(_, _, seen): &(_, _, Option<Seen>)| seen.as_ref().map(|s| s.others.programs);
        let is_crowded = threads.iter().filter_map(seen).any(|part| part > NOISE);
        // The first time to have something to compare with later.
        if closely || is_crowded || before.is_none() {
            let uses = self.programs.since_last_at(clock()).ok().flatten();
            // They may have been looked at long before the last interval.
            let uses = uses.filter(|_| before.is_some_and(|before| before.has_programs));
            for (role, cpus, seen) in &mut threads {
                if let (Some(uses), Some(cpus), Some(seen)) = (&uses, cpus, seen) {
                    let most = seen.others.programs;
                    seen.others.users = self.users(*role, cpus, uses, most);
                }
            }
            self.before.as_mut().expect("set above").has_programs = true;
        }

        let threads = threads.into_iter().map(|(role, cpus, seen)| {
            let mut thread = match role {
                Role::Timer => timer(interval),
                Role::Worker(worker) => {
                    let before = &mut self.in_flight[usize::from(worker)];
                    worker_thread(interval, usize::from(worker), self.needs, before)
                }
            };
            thread.cpus = cpus.map(|cpus| cpus.to_string());
            if let Some(seen) = seen {
                let spins = match role {
                    Role::Timer => 0.0,
                    Role::Worker(worker) => spins(&interval.workers[usize::from(worker)]),
                };
                thread.time = Some(Time {
                    works: rounded((seen.ran - spins).clamp(0.0, 1.0)),
                    waits: rounded(seen.waited.clamp(0.0, 1.0)),
                });
                thread.others = Some(seen.others);
            }
            thread.cause = cause(&thread, interval, was_throttled);
            thread
        });
        threads.collect()
    }

    /// Find the threads of the workers and of the timer. There can be others with the
    /// same names, from a test before that did not end.
    fn find(&mut self, workers: usize) {
        let is_there = |id: &i32| self.kernel.thread_times(*id).is_ok();
        self.ids.retain(|_, id| is_there(id));
        if self.ids.len() > workers || workers > MAX_WORKERS {
            return;
        }
        let mut threads = self.kernel.own_threads().unwrap_or_default();
        threads.sort_by_key(|thread| (thread.started, thread.id));
        let known = threads
            .iter()
            .filter_map(|thread| Some((Role::of_thread(&thread.name)?, thread.id)));
        self.ids = known.collect();
    }

    fn times(&self) -> BTreeMap<Role, ThreadTimes> {
        let ids = self.ids.iter();
        ids.filter_map(|(role, id)| Some((*role, self.kernel.thread_times(*id).ok()?)))
            .collect()
    }

    /// What else ran on these CPUs, the greatest first. All of them together took `most`
    /// of the time there.
    fn users(&self, role: Role, cpus: &CpuSet, uses: &Uses, most: f64) -> Vec<User> {
        let own = self.ids.get(&role);
        let there = uses.uses.iter();
        let there = there.filter(|u| cpus.contains(u.cpu) && Some(&u.thread) != own);
        let mut there: Vec<_> = there.collect();
        there.sort_by_key(|u| Reverse(u.time));
        let all = uses.length.as_secs_f64().max(1e-3) * cpus.len() as f64;
        let part = |u: &Use| u.time.as_secs_f64() / all;
        // A thread that moves around is counted where it was seen last, also for the
        // time that it has spent elsewhere.
        let sum: f64 = there.iter().map(|u| part(u)).sum();
        let here = if sum > most { most / sum } else { 1.0 };
        let users = there.into_iter().take(Others::MOST_USERS).map(|u| User {
            name: self.name(u),
            part: rounded(part(u) * here),
        });
        users.filter(|user| user.part >= LEAST).collect()
    }

    fn name(&self, u: &Use) -> String {
        let id = self.ids.iter().find(|(_, id)| **id == u.thread);
        match id {
            Some((role, _)) => format!("{role} of this test"),
            None if u.process == self.process => format!("{} of this process", u.thread_name),
            None if u.program == u.thread_name => format!("{} (pid {})", u.program, u.process),
            None => format!("{}, {} (pid {})", u.program, u.thread_name, u.process),
        }
    }
}

/// What the kernel says about a thread, as parts of the time.
struct Seen {
    ran: f64,
    waited: f64,
    others: Others,
}

/// What happened between two looks.
struct Difference<'a> {
    before: &'a Before,
    after: &'a Before,
}

impl<'a> Difference<'a> {
    fn new(before: &'a Before, after: &'a Before) -> Self {
        Self { before, after }
    }

    fn part(&self, before: Duration, after: Duration) -> f64 {
        let length = self.after.at.saturating_duration_since(self.before.at);
        let time = after.saturating_sub(before);
        time.as_secs_f64() / length.as_secs_f64().max(1e-3)
    }

    fn thread(&self, role: Role, cpus: &CpuSet, topology: &Topology) -> Option<Seen> {
        let (before, after) = (
            self.before.threads.get(&role)?,
            self.after.threads.get(&role)?,
        );
        let ran = self.part(before.ran, after.ran);
        let [idle, interrupts, stolen] = self.cpus(cpus)?;
        let count = cpus.len() as f64;
        // Most kernels count an interrupt also as time of the thread that it hit. What is
        // more than there is, was counted twice.
        let twice = (idle + interrupts + stolen + ran / count - 1.0).clamp(0.0, interrupts);
        let ran = (ran - twice * count).max(0.0);
        let others = Others {
            // Whatever is left.
            programs: rounded((1.0 - idle - interrupts - stolen - ran / count).clamp(0.0, 1.0)),
            interrupts: rounded(interrupts.min(1.0)),
            stolen: rounded(stolen.min(1.0)),
            users: Vec::new(),
            sibling: self.sibling(cpus, topology),
        };
        Some(Seen {
            ran,
            waited: self.part(before.waited, after.waited),
            others,
        })
    }

    /// The part of their time that CPUs were idle, handled interrupts, and were given
    /// away, on average.
    fn cpus(&self, cpus: &CpuSet) -> Option<[f64; 3]> {
        let mut sum = [0.0; 3];
        for cpu in cpus.iter() {
            let (before, after) = (self.before.cpus.get(&cpu)?, self.after.cpus.get(&cpu)?);
            sum[0] += self.part(before.idle, after.idle);
            sum[1] += self.part(before.interrupts, after.interrupts);
            sum[2] += self.part(before.stolen, after.stolen);
        }
        (!cpus.is_empty()).then(|| sum.map(|sum| sum / cpus.len() as f64))
    }

    /// What shares a core with the only CPU of a thread.
    fn sibling(&self, cpus: &CpuSet, topology: &Topology) -> Option<Sibling> {
        let cpu = cpus.first().filter(|_| cpus.len() == 1)?;
        let core = topology.core_of(cpu)?;
        let others: CpuSet = core.cpus.iter().filter(|other| *other != cpu).collect();
        let [idle, ..] = self.cpus(&others)?;
        Some(Sibling {
            cpus: others.to_string(),
            busy: rounded((1.0 - idle).clamp(0.0, 1.0)),
        })
    }
}

/// The part of the time in which a worker only waited for the next due time, without
/// giving up its CPU.
fn spins(window: &WorkerWindow) -> f64 {
    match window.worker_ns {
        0 => 0.0,
        all => window.spin_ns as f64 / all as f64,
    }
}

fn thread(role: Role, figures: Figures) -> Thread {
    Thread {
        role,
        cpus: None,
        time: None,
        others: None,
        silent: None,
        figures,
        cause: None,
    }
}

fn worker_thread(
    interval: &Interval,
    worker: usize,
    needs: Needs,
    in_flight: &mut Option<InFlight>,
) -> Thread {
    let window = &interval.workers[worker];
    let asked = interval.reported.rate() / interval.workers.len() as f64;
    let covered = match window.worker_ns {
        0 => interval.time.length,
        ns => Duration::from_nanos(ns),
    };
    let figures = Figures::of_worker(window, covered, Some(asked), needs, *in_flight);
    *in_flight = InFlight::of_worker(window).or(*in_flight);
    Thread {
        silent: interval.silent[worker].map(|silent| rounded(silent.as_secs_f64())),
        ..thread(Role::Worker(worker as u16), figures)
    }
}

fn timer(interval: &Interval) -> Thread {
    let secs = interval.time.length.as_secs_f64().max(1e-3);
    let requests: u64 = interval.workers.iter().map(|w| w.counts.requests).sum();
    let waited: u64 = interval.workers.iter().map(|w| w.timer_delay_sum_ns).sum();
    let missed = Failed {
        per_sec: rounded(interval.missed as f64 / secs),
        total: 0,
    };
    let figures = Figures {
        asked: Some(rounded(interval.time.rate())),
        sent: Some(rounded(interval.handed_out as f64 / secs)),
        delays: (requests > 0).then(|| Delays {
            timer: rounded(waited as f64 / requests as f64 / 1e6),
            ..Default::default()
        }),
        failed: Some(
            (interval.missed > 0)
                .then_some((Kind::Dropped, missed))
                .into_iter()
                .collect(),
        ),
        ..Default::default()
    };
    thread(Role::Timer, figures)
}

/// Why a thread is in trouble, if it is.
fn cause(thread: &Thread, interval: &Interval, was_throttled: bool) -> Option<Cause> {
    if thread.silent.is_some() {
        return Some(Cause::Silent);
    }
    let is_in_trouble = match thread.role {
        Role::Timer => {
            let delay = thread.figures.delays.map_or(0.0, |delays| delays.timer);
            interval.missed as f64 > 0.01 * interval.time.due || delay > 1.0
        }
        Role::Worker(worker) => {
            let window = &interval.workers[usize::from(worker)];
            let all = window.counts.requests + window.dropped;
            let delays =
                window.timer_delay_sum_ns + window.worker_delay_sum_ns + window.task_delay_sum_ns;
            is_late(window.counts.requests, window.delayed, delays)
                || window.dropped as f64 > 0.01 * all as f64
        }
    };
    if !is_in_trouble {
        return None;
    }
    if was_throttled {
        return Some(Cause::CpuTaken(By::Quota));
    }
    let (Some(time), Some(others)) = (thread.time, &thread.others) else {
        return Some(Cause::Unclear);
    };
    // Also with all of its CPU, it could not do what it should.
    let taken = time.waits + others.interrupts + others.stolen;
    let achieved = thread.figures.achieved().unwrap_or(1.0);
    let lacks = time.works / achieved - time.works;
    if time.works + taken > FULL && taken < LITTLE * lacks {
        return Some(Cause::NoTimeLeft);
    }
    if time.waits > WAITS {
        let takers = [
            (By::Programs, others.programs),
            (By::Interrupts, others.interrupts),
            (By::Hypervisor, others.stolen),
        ];
        let most = takers.into_iter().max_by(|a, b| a.1.total_cmp(&b.1));
        let by = most.filter(|(_, part)| *part > NOISE);
        return Some(Cause::CpuTaken(by.map_or(By::Unknown, |(by, _)| by)));
    }
    // The kernel does not know that a thread waits meanwhile.
    if others.stolen > WAITS {
        return Some(Cause::CpuTaken(By::Hypervisor));
    }
    if time.works + others.interrupts > FULL {
        return Some(match others.interrupts > MUCH {
            true => Cause::CpuTaken(By::Interrupts),
            false => Cause::NoTimeLeft,
        });
    }
    match thread.figures.delays {
        Some(delays) if delays.tasks > delays.worker.max(delays.timer) => Some(Cause::SlowTasks),
        _ => Some(Cause::Unclear),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use netanvil_topology::testing::{cpus, Machine};
    use netanvil_types::Counts;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    /// A machine with four CPUs, two per core, on which a test with two workers runs.
    /// Everything on it is counted in hundredths of a second.
    struct Lab {
        files: tempfile::TempDir,
        /// Idle, interrupts and stolen, by CPU.
        cpus: [[u64; 3]; 4],
        now: Instant,
        throttled: Arc<AtomicU64>,
        threads: Threads,
    }

    /// The IDs of the threads of the test.
    const TIMER: i32 = 11;
    const WORKERS: [i32; 2] = [12, 13];

    impl Lab {
        fn new() -> Self {
            let files = tempfile::tempdir().unwrap();
            let throttled = Arc::new(AtomicU64::new(7));
            let count = throttled.clone();
            let threads = Threads::on(
                Kernel::at(files.path()),
                Machine::with_siblings(4).topology(),
                move || Some(count.load(Ordering::Relaxed)),
            );
            let mut lab = Self {
                files,
                cpus: [[1_000; 3]; 4],
                now: Instant::now(),
                throttled,
                threads,
            };
            lab.pass([[100, 0, 0]; 4]);
            // One of the same name is left from an earlier test.
            lab.thread(9, "netanvil-io-0", 1, 3, 5, 5);
            lab.thread(TIMER, "netanvil-timer", 2, 0, 1, 0);
            lab.thread(WORKERS[0], "netanvil-io-0", 2, 2, 1, 0);
            lab.thread(WORKERS[1], "netanvil-io-1", 2, 3, 1, 0);
            lab.program("self", "netanvil-cli", 0, 1);
            lab
        }

        fn write(&self, path: &str, text: String) {
            let path = self.files.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        /// A second passes, in which each CPU has this much idle time, interrupts and
        /// stolen time.
        fn pass(&mut self, cpus: [[u64; 3]; 4]) {
            self.now += Duration::from_secs(1);
            let mut text = String::from("cpu 0 0 0 0 0 0 0 0 0 0\n");
            for (cpu, times) in cpus.into_iter().enumerate() {
                for (total, time) in self.cpus[cpu].iter_mut().zip(times) {
                    *total += time;
                }
                let [idle, interrupts, stolen] = self.cpus[cpu];
                text += &format!("cpu{cpu} 5 0 5 {idle} 0 0 {interrupts} {stolen} 0 0\n");
            }
            self.write("stat", text);
        }

        fn stat(&self, path: &str, name: &str, started: u64, cpu: usize, ran: u64) {
            let stat = format!(
                "1 ({name}) S 1 1 1 0 -1 0 0 0 0 0 {ran} 0 0 0 20 0 1 0 {started} 1 1 1 1 1 1 1 1 \
                 0 0 0 0 0 0 0 17 {cpu} 0 0"
            );
            self.write(path, stat);
        }

        /// A thread that is pinned to a CPU, with what it ran and waited in total.
        fn thread(&self, id: i32, name: &str, started: u64, cpu: usize, ran: u64, waited: u64) {
            self.stat(&format!("self/task/{id}/stat"), name, started, cpu, ran);
            let times = format!("{} {} 5\n", ran * 10_000_000, waited * 10_000_000);
            self.write(&format!("self/task/{id}/schedstat"), times);
            let status = format!("Name:\tx\nCpus_allowed_list:\t{cpu}\n");
            self.write(&format!("self/task/{id}/status"), status);
        }

        fn program(&self, id: &str, name: &str, cpu: usize, ran: u64) {
            self.stat(&format!("{id}/stat"), name, 1, cpu, ran);
        }

        fn look(&mut self, interval: &Interval) -> [Thread; 3] {
            let now = self.now;
            let threads = self.threads.look_at(|| now, interval, false);
            threads.try_into().unwrap()
        }
    }

    /// One second with 100 requests for each of two workers, all on time.
    fn on_time() -> Interval {
        let worker = |spin_ns| WorkerWindow {
            counts: Counts {
                requests: 100,
                ..Default::default()
            },
            timer_delay_sum_ns: 100 * 10_000,
            worker_delay_sum_ns: 100 * 20_000,
            task_delay_sum_ns: 100 * 5_000,
            in_flight: Some(3),
            spin_ns,
            worker_ns: 1_000_000_000,
            ..Default::default()
        };
        let second = Stretch {
            length: Duration::from_secs(1),
            due: 200.0,
        };
        Interval {
            is_first: false,
            time: second,
            reported: second,
            handed_out: 200,
            missed: 0,
            workers: vec![worker(100_000_000), worker(0)],
            silent: vec![None; 2],
        }
    }

    /// The same, but the second worker started its requests that many milliseconds
    /// late, by the reason.
    fn late(worker: u64, tasks: u64) -> Interval {
        let mut interval = on_time();
        let late = &mut interval.workers[1];
        late.delayed = 80;
        late.worker_delay_sum_ns = 100 * worker * 1_000_000;
        late.task_delay_sum_ns = 100 * tasks * 1_000_000;
        interval
    }

    fn is_about(value: f64, expected: f64) -> bool {
        (value - expected).abs() < 0.011
    }

    /// Whoever looks may have to wait for a CPU on the way to what it reads, and
    /// after it.
    #[test]
    fn a_reading_that_was_held_up_counts_from_when_it_was_done() {
        let mut lab = Lab::new();
        let second = Duration::from_secs(1);
        let now = Arc::new(Mutex::new(lab.now));
        // The clock is asked before the programs are looked at, and then between
        // the readings. A second passes in between, the first time.
        let asked = AtomicU64::new(0);
        let clock = {
            let now = now.clone();
            move || {
                let mut now = now.lock().unwrap();
                if asked.fetch_add(1, Ordering::Relaxed) == 1 {
                    *now += second;
                }
                *now
            }
        };
        // And another one after the threads have been read for the first time.
        let (time, held_up) = (now.clone(), AtomicBool::new(true));
        lab.threads.throttled = Box::new(move || {
            if held_up.swap(false, Ordering::Relaxed) {
                *time.lock().unwrap() += second;
            }
            None
        });
        lab.threads.begin_at(&clock);
        *now.lock().unwrap() += second;
        lab.thread(WORKERS[1], "netanvil-io-1", 2, 3, 41, 0);
        let threads = lab.threads.look_at(&clock, &on_time(), false);
        // It ran 0.4 s in the 2 s between the two readings of its times.
        let works = threads[2].time.unwrap().works;
        assert!(is_about(works, 0.2), "{works}");
    }

    #[test]
    fn each_thread_shows_its_cpus_and_what_else_runs_there() {
        let mut lab = Lab::new();
        lab.program("90", "idler", 3, 10);
        lab.program("91", "postgres", 3, 10);
        lab.program("92", "backup", 3, 0);
        let [timer, first, second] = lab.look(&on_time());
        assert_eq!(timer.role, Role::Timer);
        assert_eq!(second.role, Role::Worker(1));
        let all = [&timer, &first, &second].map(|thread| thread.cpus.clone().unwrap());
        assert_eq!(all, ["0", "2", "3"]);
        // It takes two looks to see what happens.
        assert_eq!(
            (first.time, &first.others, first.cause),
            (None, &None, None)
        );

        lab.pass([[90, 0, 0], [100, 0, 0], [50, 10, 0], [20, 0, 10]]);
        lab.thread(TIMER, "netanvil-timer", 2, 0, 11, 0);
        lab.thread(WORKERS[0], "netanvil-io-0", 2, 2, 41, 1);
        lab.thread(WORKERS[1], "netanvil-io-1", 2, 3, 31, 0);
        lab.program("91", "postgres", 3, 35);
        lab.program("92", "backup", 3, 5);
        let [timer, first, second] = lab.look(&on_time());
        let time = first.time.unwrap();
        // It ran for 0.4 s, and polled for 0.1 s of it.
        assert!(is_about(time.works, 0.3) && is_about(time.waits, 0.01));
        let others = first.others.unwrap();
        assert!(
            others.programs < 0.02 && is_about(others.interrupts, 0.1),
            "{others:?}"
        );
        let sibling = others.sibling.unwrap();
        assert_eq!(sibling.cpus, "3");
        assert!(is_about(sibling.busy, 0.8));

        let others = second.others.unwrap();
        assert!(
            is_about(others.programs, 0.4) && is_about(others.stolen, 0.1),
            "{others:?}"
        );
        let users: Vec<_> = others.users.iter().map(|u| (&*u.name, u.part)).collect();
        assert_eq!(
            users,
            [("postgres (pid 91)", 0.25), ("backup (pid 92)", 0.05)]
        );
        assert!(is_about(timer.time.unwrap().works, 0.1));
        // All of them do what they should.
        assert_eq!((timer.cause, first.cause, second.cause), (None, None, None));
    }

    #[test]
    fn workers_report_before_their_first_interval_ends() {
        let mut interval = on_time();
        for worker in &mut interval.workers {
            (worker.counts.requests, worker.worker_ns) = (87, 900_000_000);
        }
        assert_eq!(interval.covered(), Duration::from_millis(900));
        let mut lab = Lab::new();
        let [_, first, _] = lab.look(&interval);
        assert_eq!(first.figures.sent, None, "nobody knows what was in flight");
        let mut lab = Lab::new();
        interval.is_first = true;
        let [_, first, _] = lab.look(&interval);
        assert_eq!(first.figures.asked, Some(100.0));
        // 87 have an outcome and 3 have not.
        assert_eq!(first.figures.sent, Some(100.0));
        // A silent worker has sent nothing, and says nothing about the others.
        interval.workers[1] = WorkerWindow::default();
        assert_eq!(interval.covered(), Duration::from_millis(900));
    }

    #[test]
    fn a_late_thread_says_why() {
        let causes = |cpu: [u64; 3], ran: u64, waited, worker, tasks, throttled| {
            let mut lab = Lab::new();
            lab.look(&on_time());
            lab.pass([[100, 0, 0], [100, 0, 0], [100, 0, 0], cpu]);
            lab.thread(WORKERS[1], "netanvil-io-1", 2, 3, 1 + ran, waited);
            lab.throttled.fetch_add(throttled, Ordering::Relaxed);
            let [timer, first, second] = lab.look(&late(worker, tasks));
            assert_eq!((timer.cause, first.cause), (None, None));
            second.cause.unwrap()
        };
        let programs = causes([20, 0, 5], 30, 40, 9, 1, 0);
        assert_eq!(programs, Cause::CpuTaken(By::Programs));
        // More than anything else is still not more than nothing.
        let unknown = causes([70, 0, 0], 29, 40, 9, 1, 0);
        assert_eq!(unknown, Cause::CpuTaken(By::Unknown));
        // It does not wait, as far as the kernel knows.
        let hypervisor = causes([40, 0, 30], 30, 0, 9, 1, 0);
        assert_eq!(hypervisor, Cause::CpuTaken(By::Hypervisor));
        let interrupts = causes([0, 40, 0], 60, 1, 9, 1, 0);
        assert_eq!(interrupts, Cause::CpuTaken(By::Interrupts));
        assert_eq!(causes([0, 4, 0], 96, 1, 9, 1, 0), Cause::NoTimeLeft);
        assert_eq!(causes([60, 0, 0], 40, 1, 1, 9, 0), Cause::SlowTasks);
        assert_eq!(causes([60, 0, 0], 40, 1, 9, 1, 0), Cause::Unclear);
        let quota = causes([60, 0, 0], 40, 1, 9, 1, 3);
        assert_eq!(quota, Cause::CpuTaken(By::Quota));
    }

    /// Whoever moves interrupts away then, or ends another program, gains nothing.
    #[test]
    fn others_are_not_to_blame_for_too_much_load() {
        let cause = |part_done: f64, ran: u64, waited, cpu: [u64; 3]| {
            let mut lab = Lab::new();
            lab.look(&on_time());
            lab.pass([[100, 0, 0], [100, 0, 0], [100, 0, 0], cpu]);
            lab.thread(WORKERS[1], "netanvil-io-1", 2, 3, 1 + ran, waited);
            let mut interval = late(9, 1);
            interval.workers[1].counts.requests = (100.0 * part_done) as u64;
            interval.workers[1].dropped = 100 - interval.workers[1].counts.requests;
            let [_, _, second] = lab.look(&interval);
            second.cause.unwrap()
        };
        // Also with all of its CPU, it would do a third of what it should.
        assert_eq!(cause(0.3, 91, 6, [0, 6, 0]), Cause::NoTimeLeft);
        // Here, what others take is what it needs.
        let interrupts = Cause::CpuTaken(By::Interrupts);
        assert_eq!(cause(1.0, 91, 6, [0, 6, 0]), interrupts);
        // With all of its CPU, it would do twice as much.
        let programs = Cause::CpuTaken(By::Programs);
        assert_eq!(cause(0.3, 50, 50, [0, 0, 0]), programs);
        // But not if it needs that of several. The next interval is a little different,
        // and the cause is the same.
        for (works, waits) in [(79, 21), (76, 24), (73, 27)] {
            assert_eq!(cause(0.3, works, waits, [0, 0, 0]), Cause::NoTimeLeft);
        }
        // Without them, it would do all of it.
        assert_eq!(cause(0.8, 76, 24, [0, 0, 0]), programs);
        // There is time left, so it is something else.
        assert_eq!(cause(0.3, 50, 1, [49, 0, 0]), Cause::Unclear);
    }

    /// Such programs are counted where they were last, with all of their time.
    #[test]
    fn nobody_uses_more_of_a_cpu_than_there_is() {
        let mut lab = Lab::new();
        lab.program("90", "server", 3, 10);
        lab.program("91", "helper", 3, 10);
        lab.look(&on_time());
        lab.pass([[100, 0, 0], [100, 0, 0], [100, 0, 0], [0, 6, 0]]);
        lab.thread(WORKERS[1], "netanvil-io-1", 2, 3, 85, 6);
        lab.program("90", "server", 3, 40);
        lab.program("91", "helper", 3, 11);
        let [_, _, second] = lab.look(&on_time());
        let others = second.others.unwrap();
        assert!(is_about(others.programs, 0.1), "{others:?}");
        // 31 hundredths of a second, of which there was room for 10.
        let users: Vec<_> = others.users.iter().map(|u| &*u.name).collect();
        assert_eq!(users, ["server (pid 90)"]);
        assert!(is_about(others.users[0].part, 0.097), "{others:?}");
    }

    /// Interrupts are also counted as the time of the thread that they hit.
    #[test]
    fn interrupts_are_counted_once() {
        let looks = |cpu: [u64; 3], ran: u64| {
            let mut lab = Lab::new();
            lab.look(&on_time());
            lab.pass([[100, 0, 0], [100, 0, 0], [100, 0, 0], cpu]);
            lab.thread(WORKERS[1], "netanvil-io-1", 2, 3, 1 + ran, 0);
            let [_, _, second] = lab.look(&on_time());
            let others = second.others.unwrap();
            [
                second.time.unwrap().works,
                others.interrupts,
                others.programs,
            ]
        };
        for (cpu, ran, expected) in [
            ([0, 6, 0], 100, [0.94, 0.06, 0.0]),
            ([30, 6, 0], 70, [0.64, 0.06, 0.0]),
            // Here, they hit something else.
            ([20, 6, 0], 60, [0.6, 0.06, 0.14]),
            // What cannot come from interrupts is a mistake of measurement, which stays.
            ([10, 2, 0], 95, [0.93, 0.02, 0.0]),
        ] {
            let seen = looks(cpu, ran);
            let is_right = seen.iter().zip(expected).all(|(a, b)| is_about(*a, b));
            assert!(is_right, "{cpu:?} {ran}: {seen:?}");
        }
    }

    #[test]
    fn a_thread_in_trouble_is_named_also_if_the_kernel_says_nothing() {
        let mut threads = Threads::on(
            Kernel::at("/nowhere"),
            Machine::simple(2).topology(),
            || None,
        );
        let mut interval = late(9, 1);
        threads.look(&interval, false);
        let looked = threads.look(&interval, false);
        assert_eq!(
            (looked[2].cause, &looked[2].cpus),
            (Some(Cause::Unclear), &None)
        );
        assert_eq!((looked[2].time, &looked[2].others), (None, &None));
        assert_eq!(looked[1].cause, None);
        // Requests that it did not take count, too.
        interval.workers[0].dropped = 5;
        assert_eq!(
            threads.look(&interval, false)[1].cause,
            Some(Cause::Unclear)
        );

        interval.silent[0] = Some(Duration::from_millis(4_200));
        let looked = threads.look(&interval, false);
        assert_eq!(
            (looked[1].silent, looked[1].cause),
            (Some(4.2), Some(Cause::Silent))
        );
    }

    #[test]
    fn the_timer_thread_answers_for_what_it_is_late_with() {
        let mut lab = Lab::new();
        let mut interval = on_time();
        interval.workers[0].dropped = 50;
        let [timer, first, _] = lab.look(&interval);
        assert_eq!(timer.cause, None);
        assert_eq!(first.cause, Some(Cause::Unclear));
        assert_eq!(
            (timer.figures.asked, timer.figures.sent),
            (Some(200.0), Some(200.0))
        );

        (interval.missed, interval.handed_out) = (30, 170);
        let [timer, ..] = lab.look(&interval);
        assert_eq!(timer.cause, Some(Cause::Unclear));
        assert_eq!(timer.figures.sent, Some(170.0));
        assert_eq!(timer.figures.failed(Kind::Dropped).unwrap().per_sec, 30.0);

        interval = on_time();
        for worker in &mut interval.workers {
            worker.timer_delay_sum_ns = 100 * 2_000_000;
        }
        let [timer, ..] = lab.look(&interval);
        assert_eq!(timer.cause, Some(Cause::Unclear));
        assert_eq!(timer.figures.delays.unwrap().timer, 2.0);
    }

    #[test]
    fn whoever_begins_to_look_knows_the_times_after_one_interval() {
        let mut lab = Lab::new();
        // Without that, the first look has nothing to compare with.
        assert_eq!(lab.look(&on_time())[1].time, None);
        assert_eq!(lab.look(&on_time())[1].figures.sent, Some(100.0));

        // Much later: nobody has looked in between.
        lab.pass([[100, 0, 0]; 4]);
        lab.thread(WORKERS[0], "netanvil-io-0", 2, 2, 500, 90);
        lab.program("91", "postgres", 2, 300);
        let now = lab.now;
        lab.threads.begin_at(|| now);
        lab.pass([[100, 0, 0], [100, 0, 0], [20, 0, 0], [100, 0, 0]]);
        lab.thread(WORKERS[0], "netanvil-io-0", 2, 2, 560, 90);
        lab.program("91", "postgres", 2, 320);
        let [_, first, _] = lab.look(&on_time());
        let users = first.others.unwrap().users;
        assert_eq!((&*users[0].name, users[0].part), ("postgres (pid 91)", 0.2));
        let expected = Time {
            // Of 60 %, a tenth was only waiting.
            works: 0.5,
            waits: 0.0,
        };
        assert_eq!(first.time, Some(expected));
        // How many were in flight at the beginning is not known.
        assert_eq!(first.figures.sent, None);
        assert_eq!(lab.look(&on_time())[1].figures.sent, Some(100.0));
    }

    #[test]
    fn who_uses_a_cpu_is_looked_up_only_if_somebody_wants_to_know() {
        let mut lab = Lab::new();
        lab.program("91", "tiny", 2, 10);
        lab.look(&on_time());
        let next = |lab: &mut Lab, ran, closely| {
            lab.pass([[100, 0, 0], [100, 0, 0], [99, 0, 0], [100, 0, 0]]);
            lab.program("91", "tiny", 2, ran);
            let now = lab.now;
            let threads = lab.threads.look_at(|| now, &on_time(), closely);
            threads[1].others.clone().unwrap().users
        };
        // The CPUs are as good as free.
        assert_eq!(next(&mut lab, 11, false), []);
        // The last look at the programs was not at the start of this interval.
        assert_eq!(next(&mut lab, 12, true), []);
        let users = next(&mut lab, 13, true);
        assert_eq!((&*users[0].name, users[0].part), ("tiny (pid 91)", 0.01));
    }

    #[test]
    fn a_thread_without_a_cpu_of_its_own_competes_with_the_others_of_the_test() {
        let mut lab = Lab::new();
        let own = std::process::id();
        for (id, name) in [(TIMER, "netanvil-timer"), (WORKERS[0], "netanvil-io-0")] {
            lab.write(
                &format!("self/task/{id}/status"),
                "Cpus_allowed_list:\t0-1\n".into(),
            );
            lab.stat(&format!("{own}/task/{id}/stat"), name, 2, 0, 10);
        }
        // With two threads, so they are looked at one by one.
        let process = |ran| {
            let stat = format!(
                "1 (netanvil-cli) S 1 1 1 0 -1 0 0 0 0 0 {ran} 0 0 0 20 0 3 0 1 1 1 1 1 1 1 1 1 0 0 \
                 0 0 0 0 0 17 0 0 0"
            );
            stat
        };
        lab.write(&format!("{own}/stat"), process(20));
        lab.look(&on_time());
        for round in 1..=2 {
            lab.pass([[20, 0, 0], [80, 0, 0], [100, 0, 0], [100, 0, 0]]);
            let stat = |id: i32| format!("{own}/task/{id}/stat");
            lab.stat(&stat(TIMER), "netanvil-timer", 2, 0, 10 + 30 * round);
            lab.stat(&stat(WORKERS[0]), "netanvil-io-0", 2, 1, 10 + 60 * round);
            lab.stat(&stat(99), "helper", 2, 1, 10 * round);
            lab.write(&format!("{own}/stat"), process(20 + 100 * round));
            let [timer, ..] = lab.look(&on_time());
            assert_eq!(timer.cpus.as_deref(), Some("0-1"));
            let others = timer.others.unwrap();
            assert!(is_about(others.programs, 0.5), "{others:?}");
            assert_eq!(others.sibling, None);
            if round == 2 {
                let users: Vec<_> = others.users.iter().map(|u| (&*u.name, u.part)).collect();
                let expected = [
                    ("worker 0 of this test", 0.3),
                    ("helper of this process", 0.05),
                ];
                assert_eq!(users, expected);
            }
        }
    }

    #[test]
    fn two_intervals_make_one() {
        let mut both = late(9, 1);
        let mut later = on_time();
        later.missed = 2;
        later.silent[1] = Some(Duration::from_secs(5));
        both.merge(later);
        let both_seconds = Stretch {
            length: Duration::from_secs(2),
            due: 400.0,
        };
        assert_eq!([both.time, both.reported], [both_seconds; 2]);
        assert_eq!((both.handed_out, both.missed), (400, 2));
        assert_eq!(both.workers[1].counts.requests, 200);
        assert_eq!(both.workers[1].delayed, 80);
        assert!(both.silent[1].is_some());
    }

    /// The real files, and threads with the names that the engine gives them.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_threads_of_this_process_are_found() {
        let (stop, wait) = std::sync::mpsc::channel::<()>();
        let (runs, has_name) = std::sync::mpsc::channel();
        let name = std::thread::Builder::new().name("netanvil-timer".into());
        let thread = name.spawn(move || {
            // It gives itself its name, before this.
            runs.send(()).unwrap();
            wait.recv()
        });
        let thread = thread.unwrap();
        has_name.recv().unwrap();
        let mut threads = Threads::new(Needs::default(), || None);
        let looked = threads.look(&on_time(), false);
        let allowed = netanvil_topology::affinity(netanvil_topology::Thread::Current).unwrap();
        assert_eq!(looked[0].cpus, Some(allowed.to_string()));
        assert!(Path::new("/proc/self/task").exists());
        drop(stop);
        thread.join().unwrap().unwrap_err();
        assert_eq!(cpus("0-1").len(), 2);
    }
}
