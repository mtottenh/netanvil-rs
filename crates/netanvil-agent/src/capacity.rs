//! What this node can take: how much a plugin may use, and whether threads of
//! earlier tests are still in the way.

use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use netanvil_types::{PluginLimits, TestConfig};

/// The longest load timeout that a test may ask for, unless the operator decides
/// otherwise: as long as an agent waits for the start of a test.
pub const MAX_PLUGIN_LOAD_TIMEOUT: Duration = netanvil_proto::AGENT_START_TIMEOUT;

/// The same for the call timeout.
pub const MAX_PLUGIN_CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// The largest limits that a test may ask for on a node with `cores` workers.
///
/// Every worker has its own instance of the plugin, so all of them together
/// can use half of the memory.
pub(crate) fn default_plugin_limits(cores: usize) -> PluginLimits {
    let half_mb = memory_bytes().unwrap_or(0) / 2 / (1 << 20);
    let per_core = half_mb / cores.max(1) as u64;
    let default = PluginLimits::default();
    PluginLimits {
        load_timeout_ms: MAX_PLUGIN_LOAD_TIMEOUT.as_millis() as u64,
        call_timeout_ms: MAX_PLUGIN_CALL_TIMEOUT.as_millis() as u64,
        // Tests that ask for nothing special should always run.
        memory_mb: (per_core as u32).clamp(default.memory_mb, *PluginLimits::MEMORY_MB.end()),
    }
}

/// The memory of the machine or of the container, whichever is smaller.
fn memory_bytes() -> Option<u64> {
    let info = std::fs::read_to_string("/proc/meminfo").ok()?;
    let total = info.lines().find_map(|l| l.strip_prefix("MemTotal:"))?;
    let total: u64 = total.trim().strip_suffix(" kB")?.parse().ok()?;
    let group = std::fs::read_to_string("/sys/fs/cgroup/memory.max").ok();
    let group = group.and_then(|max| max.trim().parse().ok());
    Some((total * 1024).min(group.unwrap_or(u64::MAX)))
}

/// Refuse a test whose plugin may use more than `max`. `config.num_cores` must
/// be known.
pub(crate) fn check_plugin_limits(
    config: &TestConfig,
    max: &PluginLimits,
    cores: usize,
) -> Result<(), String> {
    let Some(plugin) = &config.plugin else {
        return Ok(());
    };
    let asked = &plugin.limits;
    let too_high = |what: &str, asked: String, max: String| {
        Err(format!(
            "this agent allows plugins {what} of at most {max}, but the test asks for {asked}"
        ))
    };
    let mib = |mb: u64| format!("{mb} MiB");
    let ms = |ms: u64| format!("{ms} ms");
    if asked.load_timeout_ms > max.load_timeout_ms {
        return too_high(
            "a load timeout",
            ms(asked.load_timeout_ms),
            ms(max.load_timeout_ms),
        );
    }
    if asked.call_timeout_ms > max.call_timeout_ms {
        return too_high(
            "a call timeout",
            ms(asked.call_timeout_ms),
            ms(max.call_timeout_ms),
        );
    }
    if asked.memory_mb > max.memory_mb {
        return too_high(
            "memory",
            mib(asked.memory_mb.into()),
            mib(max.memory_mb.into()),
        );
    }
    // A test may start more workers than there are cores.
    let total = |mb: u32, cores: usize| u64::from(mb) * cores as u64;
    let (asked, max) = (
        total(asked.memory_mb, config.num_cores),
        total(max.memory_mb, cores),
    );
    if asked > max {
        return too_high("memory on all cores together", mib(asked), mib(max));
    }
    Ok(())
}

/// The thread of a test whose plugin is loading.
#[derive(Debug)]
pub(crate) struct LoadingThread {
    thread: JoinHandle<()>,
    /// When the time limit of the plugin should have ended the loading.
    due: Instant,
}

/// How far a thread may exceed the time limit of its plugin.
const GRACE: Duration = Duration::from_secs(5);

impl LoadingThread {
    pub fn new(thread: JoinHandle<()>, load_timeout: Duration) -> Self {
        let due = Instant::now() + load_timeout + GRACE;
        Self { thread, due }
    }

    pub fn is_running(&self) -> bool {
        !self.thread.is_finished()
    }
}

/// How many threads of tests that were abandoned while loading are in the way
/// of a new test. A single one is tolerated until it is overdue, but they must
/// not pile up.
pub(crate) fn stuck<'a>(abandoned: impl Iterator<Item = &'a LoadingThread>) -> usize {
    let now = Instant::now();
    let (mut running, mut overdue) = (0, 0);
    for thread in abandoned.filter(|thread| thread.is_running()) {
        running += 1;
        overdue += usize::from(now >= thread.due);
    }
    overdue.max(running.max(1) - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_limits_are_valid_and_depend_on_the_number_of_cores() {
        let few = default_plugin_limits(1);
        let many = default_plugin_limits(100_000);
        assert!(few.memory_mb > many.memory_mb, "{few:?}");
        assert_eq!(many.memory_mb, PluginLimits::default().memory_mb);
        assert!(PluginLimits::MEMORY_MB.contains(&few.memory_mb));
        assert!(memory_bytes().unwrap() > 1 << 28);
    }

    #[test]
    fn abandoned_threads_do_not_pile_up() {
        let (end, ended) = flume::bounded::<()>(0);
        let loading = |due: Instant| {
            let ended = ended.clone();
            let thread = std::thread::spawn(move || {
                let _ = ended.recv();
            });
            LoadingThread { thread, due }
        };
        let now = Instant::now();
        let later = now + Duration::from_secs(3600);
        let threads = [loading(later), loading(later), loading(now), loading(now)];
        assert_eq!(stuck(threads[..1].iter()), 0);
        assert_eq!(stuck(threads[..2].iter()), 1);
        assert_eq!(stuck(threads[2..3].iter()), 1);
        assert_eq!(stuck(threads[1..].iter()), 2);
        drop(end);
        while threads.iter().any(LoadingThread::is_running) {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(stuck(threads.iter()), 0);
    }
}
