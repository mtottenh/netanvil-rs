//! What this node can take: how much a plugin may use, and whether threads of
//! earlier tests are still in the way.

use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use netanvil_types::{PluginLimits, TestConfig};

/// The largest limits that a test may ask for on a node with `cores` workers.
///
/// Every worker has its own instance of the plugin, so all of them together
/// can use half of the memory. Loading may take no longer than an agent waits
/// for the start of a test.
pub(crate) fn default_plugin_limits(cores: usize) -> PluginLimits {
    let half_mb = memory_bytes().unwrap_or(0) / 2 / (1 << 20);
    let per_core = half_mb / cores.max(1) as u64;
    let default = PluginLimits::default();
    PluginLimits {
        load_timeout_ms: netanvil_proto::AGENT_START_TIMEOUT.as_millis() as u64,
        call_timeout_ms: 5_000,
        // Tests that ask for nothing special should always run.
        memory_mb: (per_core as u32).clamp(default.memory_mb, 2048),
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

/// A test that was abandoned while its plugin was loading.
#[derive(Debug)]
struct Abandoned {
    thread: JoinHandle<()>,
    /// When the time limit of the plugin should have ended it.
    due: Instant,
}

/// Keeps track of abandoned tests, whose threads go on until the time limit of
/// their plugin.
#[derive(Debug, Default)]
pub(crate) struct AbandonedTests(Vec<Abandoned>);

/// How far a thread may exceed the time limit of its plugin.
const GRACE: Duration = Duration::from_secs(5);

impl AbandonedTests {
    pub fn add(&mut self, thread: JoinHandle<()>, load_timeout: Duration) {
        let due = Instant::now() + load_timeout + GRACE;
        self.0.push(Abandoned { thread, due });
    }

    /// How many threads are in the way of a new test. The latest one is
    /// tolerated until it is overdue, but they must not pile up.
    pub fn stuck(&mut self) -> usize {
        self.0.retain(|test| !test.thread.is_finished());
        let now = Instant::now();
        let overdue = self.0.iter().filter(|test| now >= test.due).count();
        overdue.max(self.0.len().saturating_sub(1))
    }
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
        assert!(few.memory_mb <= 2048);
        assert!(memory_bytes().unwrap() > 1 << 28);
    }

    #[test]
    fn abandoned_threads_do_not_pile_up() {
        let mut tests = AbandonedTests::default();
        let (end, ended) = std::sync::mpsc::channel::<()>();
        let ended = std::sync::Arc::new(std::sync::Mutex::new(ended));
        let mut spawn = |due: Instant| {
            let ended = ended.clone();
            let thread = std::thread::spawn(move || {
                let _ = ended.lock().unwrap().recv();
            });
            tests.0.push(Abandoned { thread, due });
            tests.stuck()
        };
        let later = Instant::now() + Duration::from_secs(3600);
        assert_eq!(spawn(later), 0);
        assert_eq!(spawn(later), 1);
        assert_eq!(spawn(Instant::now()), 2);
        drop(end);
        while tests.stuck() > 0 || !tests.0.is_empty() {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
