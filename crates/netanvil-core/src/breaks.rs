//! Breaks for a real-time thread that can be busy all the time.
//!
//! Linux does not let real-time threads have a CPU to themselves. By default,
//! they may use 950 ms of each second (`sched_rt_runtime_us` of
//! `sched_rt_period_us`), or, since Linux 6.12, other threads that want the CPU
//! get 50 ms of each second. A thread that wants more is stopped for the rest of
//! the second, all at once. For the timer that meant 50 ms without requests,
//! and then a burst.
//!
//! So it gives the time away itself, a little at a time: the kernel only acts if
//! the limit has been reached. Nobody has to know when its periods begin,
//! because the share is right in all of them.
//!
//! The kernel counts for each CPU. Every such thread therefore has [`Breaks`]
//! of its own, and needs a CPU of its own.

#![allow(
    clippy::disallowed_methods,
    reason = "breaks are counted in the CPU time the thread has used, which only goes with the real clock"
)]

use std::path::Path;
use std::time::{Duration, Instant};

/// Length of a break. It has to be short compared to the time for which the timer
/// hands out requests in advance (`HANDOUT_LEAD`), so that it delays none; but
/// falling asleep and waking up cost a few microseconds of it.
const BREAK: Duration = Duration::from_micros(100);

/// What the kernel leaves to real-time threads by default. Never use more, even
/// if there is no limit: newer kernels have the second kind of limit in the
/// module documentation apart from the setting, and kernel threads of this CPU
/// need a little time in any case.
const DEFAULT_LIMIT: f64 = 0.95;

/// Kept free below the limit. The kernel's own count includes interrupts and
/// waking up, and there can be other real-time threads.
const RESERVE: f64 = 0.05;

/// With less than this, real-time priority does more harm than good.
const LEAST_LIMIT: f64 = 0.5;

/// Makes a thread sleep for a certain share of the time. Sleep that it gets
/// anyway counts, so there are none unless the thread is close to its limit.
#[derive(Debug)]
pub struct Breaks {
    /// Sleep owed per time awake. 0 = no breaks.
    rate: f64,
    owed: Duration,
    /// Time and CPU time up to which `owed` is known.
    counted: (Instant, Duration),
    /// There cannot be a break before this time, even if the thread is awake
    /// until then. Asking for the CPU time is a system call.
    next_check: Instant,
}

impl Breaks {
    /// For threads that the scheduler treats like all others.
    pub fn none() -> Self {
        Self::with_awake_share(1.0)
    }

    /// Be awake for at most this share of the time (above 0, at most 1).
    pub fn with_awake_share(share: f64) -> Self {
        assert!(share > 0.0 && share <= 1.0, "not a share: {share}");
        let now = Instant::now();
        Self {
            rate: (1.0 - share) / share,
            owed: Duration::ZERO,
            // CPU time of the thread that will use this, which is not
            // necessarily this one: started by the first check.
            counted: (now, Duration::MAX),
            next_check: now,
        }
    }

    /// For at most this share of the time, the thread is awake.
    #[cfg(test)]
    pub(crate) fn awake_share(&self) -> f64 {
        1.0 / (1.0 + self.rate)
    }

    /// Take a break if one is due.
    pub(crate) fn take_if_due(&mut self) {
        if self.rate == 0.0 || Instant::now() < self.next_check {
            return;
        }
        self.count();
        if self.owed >= BREAK {
            // One at a time, and one more next time if this check was late. The
            // rest is forgotten, however long the last check was ago.
            self.owed = self.owed.min(2 * BREAK);
            std::thread::sleep(BREAK);
            self.count();
        }
        let missing = BREAK.saturating_sub(self.owed);
        self.next_check = self.counted.0 + missing.div_f64(self.rate);
    }

    fn count(&mut self) {
        let (now, cpu) = (Instant::now(), thread_cpu_time());
        // The kernel's measure of time awake. A clock alone would not do: a wait
        // that is over at once, or a break cut short, looks like sleep.
        let awake = cpu.saturating_sub(self.counted.1);
        let asleep = (now - self.counted.0).saturating_sub(awake);
        // Nothing is saved up for later. The kernel would not do that either.
        self.owed = (self.owed + awake.mul_f64(self.rate)).saturating_sub(asleep);
        self.counted = (now, cpu);
    }
}

/// CPU time the current thread has used.
fn thread_cpu_time() -> Duration {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is valid for writing. This clock always exists.
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) };
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

/// The share of the time for which a real-time thread may be awake without
/// being stopped. `None` if the limit is too low to be of use.
pub(crate) fn real_time_share() -> Option<f64> {
    share_within(real_time_limit(
        Path::new("/proc"),
        Path::new("/sys/fs/cgroup"),
    ))
}

fn share_within(limit: f64) -> Option<f64> {
    (limit >= LEAST_LIMIT).then(|| limit.min(DEFAULT_LIMIT) - RESERVE)
}

/// The limit of the system, or that of our control group if it is lower. Only
/// version 1 of control groups has one, and only if the kernel was built with
/// `CONFIG_RT_GROUP_SCHED`. (A group without any real-time budget cannot have
/// real-time threads to begin with.)
fn real_time_limit(proc: &Path, cgroups: &Path) -> f64 {
    let system = proc.join("sys/kernel");
    let system = limit_from(
        &system.join("sched_rt_runtime_us"),
        &system.join("sched_rt_period_us"),
    );
    let groups = std::fs::read_to_string(proc.join("self/cgroup")).unwrap_or_default();
    // `hierarchy:controllers:/path`
    let group = groups.lines().find_map(|line| {
        let (controllers, path) = line.split_once(':')?.1.split_once(':')?;
        let has_cpu = controllers.split(',').any(|name| name == "cpu");
        has_cpu.then(|| (controllers, path.trim_start_matches('/')))
    });
    let group = group.and_then(|(controllers, path)| {
        let root = cgroups.join(controllers);
        // In a container, the path may be that outside of it.
        [root.join(path), root].iter().find_map(|dir| {
            limit_from(
                &dir.join("cpu.rt_runtime_us"),
                &dir.join("cpu.rt_period_us"),
            )
        })
    });
    system.unwrap_or(DEFAULT_LIMIT).min(group.unwrap_or(1.0))
}

fn limit_from(runtime: &Path, period: &Path) -> Option<f64> {
    let read = |path| -> Option<f64> { std::fs::read_to_string(path).ok()?.trim().parse().ok() };
    let (runtime, period) = (read(runtime)?, read(period)?);
    // -1 = unlimited
    Some(match runtime < 0.0 {
        true => 1.0,
        false => runtime / period,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: [(&str, &str, Option<f64>); 5] = [
        ("950000", "1000000", Some(0.9)),
        ("-1", "1000000", Some(0.9)),
        ("990000", "1000000", Some(0.9)),
        ("600000", "1000000", Some(0.55)),
        ("100000", "1000000", None),
    ];

    fn is_close(a: Option<f64>, b: Option<f64>) -> bool {
        match (a, b) {
            (Some(a), Some(b)) => (a - b).abs() < 1e-9,
            (a, b) => a == b,
        }
    }

    #[test]
    fn the_share_follows_the_limits_of_system_and_group() {
        let dir = tempfile::tempdir().unwrap();
        let (proc, cgroups) = (dir.path().join("proc"), dir.path().join("cgroup"));
        assert_eq!(real_time_limit(&proc, &cgroups), DEFAULT_LIMIT);

        let group = cgroups.join("cpu,cpuacct/tests/one");
        for dir in [&proc.join("sys/kernel"), &proc.join("self"), &group] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let system = proc.join("sys/kernel");
        for (runtime, period, expected) in LIMITS {
            std::fs::write(system.join("sched_rt_runtime_us"), runtime).unwrap();
            std::fs::write(system.join("sched_rt_period_us"), period).unwrap();
            let share = share_within(real_time_limit(&proc, &cgroups));
            assert!(is_close(share, expected), "{runtime}: {share:?}");
        }

        std::fs::write(system.join("sched_rt_runtime_us"), "950000\n").unwrap();
        let groups = "3:memory:/other\n2:cpu,cpuacct:/tests/one\n0::/\n";
        std::fs::write(proc.join("self/cgroup"), groups).unwrap();
        std::fs::write(group.join("cpu.rt_period_us"), "1000000\n").unwrap();
        std::fs::write(group.join("cpu.rt_runtime_us"), "700000\n").unwrap();
        let share = share_within(real_time_limit(&proc, &cgroups));
        assert!(is_close(share, Some(0.65)), "{share:?}");
    }

    #[test]
    fn sleep_that_happens_anyway_replaces_breaks() {
        let mut breaks = Breaks::with_awake_share(0.5);
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(1));
            breaks.take_if_due();
            assert_eq!(breaks.owed, Duration::ZERO);
        }
    }

    #[test]
    fn a_long_time_awake_leads_to_two_breaks_at_most() {
        let mut breaks = Breaks::with_awake_share(0.5);
        breaks.owed = Duration::from_secs(3600);
        breaks.counted = (Instant::now(), thread_cpu_time());
        breaks.take_if_due();
        assert!(breaks.owed < 2 * BREAK, "{:?}", breaks.owed);
    }
}
