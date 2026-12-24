//! Which CPUs a test keeps. Alone in its process, because the claims of all
//! tests in a process depend on each other.

mod common;

use std::time::{Duration, Instant};

use common::run_test;
use netanvil_core::leftover_threads;
use netanvil_core::placement::CpuClaim;
use netanvil_topology::CpuSet;
use netanvil_types::{
    ExecutionResult, HttpRequestSpec, NoopPacketSource, RequestContext, RequestExecutor, TestConfig,
};

/// Blocks its thread, which an executor must not do, until the channel closes.
struct Stuck(flume::Receiver<()>);

impl RequestExecutor for Stuck {
    type Spec = HttpRequestSpec;
    type PacketSource = NoopPacketSource;

    async fn execute(&self, _: &HttpRequestSpec, _: &RequestContext) -> ExecutionResult {
        let _ = self.0.recv();
        panic!("the test is over");
    }
}

/// CPUs that the next test would get.
fn free_cpus(among: &CpuSet) -> CpuSet {
    let claim = CpuClaim::new(among.len()).unwrap();
    &claim.hot_cpus() & among
}

#[test]
fn a_thread_that_is_left_behind_keeps_its_cpu() {
    let (release, blocked) = flume::bounded(0);
    let config = TestConfig {
        targets: vec!["http://mock.test/".into()],
        duration: Duration::from_millis(100),
        num_cores: 1,
        drain_timeout: Some(Duration::ZERO),
        ..Default::default()
    };
    // For the timer thread and the worker.
    let used = CpuClaim::new(1).unwrap().hot_cpus();
    assert_eq!(free_cpus(&used), used);
    let result = run_test(config, move |_| Stuck(blocked.clone())).unwrap();
    assert_eq!(result.stuck_threads, 1);
    assert_eq!(free_cpus(&used), CpuSet::new());

    drop(release);
    let deadline = Instant::now() + Duration::from_secs(10);
    while leftover_threads(Duration::ZERO) > 0 {
        assert!(Instant::now() < deadline, "the thread never ended");
        std::thread::sleep(Duration::from_millis(1));
    }
    // Whoever has waited for the threads need not wait for the CPUs as well.
    assert_eq!(free_cpus(&used), used);
}
