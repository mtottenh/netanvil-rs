//! What has to be there before a test is ready. Alone in its process, because it
//! looks at all of its threads.
#![cfg(target_os = "linux")]

mod common;

use std::time::Duration;

use common::http_test;
use netanvil_types::{
    ExecutionResult, HttpRequestSpec, NoopPacketSource, RequestContext, RequestExecutor, TestConfig,
};

struct Unused;

impl RequestExecutor for Unused {
    type Spec = HttpRequestSpec;
    type PacketSource = NoopPacketSource;

    async fn execute(&self, _: &HttpRequestSpec, _: &RequestContext) -> ExecutionResult {
        panic!("the test must not start");
    }
}

/// Thread id of the timer thread.
fn timer() -> Option<libc::pid_t> {
    let threads = std::fs::read_dir("/proc/self/task").unwrap();
    threads.flatten().find_map(|thread| {
        let name = std::fs::read_to_string(thread.path().join("comm")).ok()?;
        let id = thread.file_name().to_str()?.parse().ok()?;
        (name.trim() == "netanvil-timer").then_some(id)
    })
}

/// Whether this process may give a thread real-time priority.
fn may_have_real_time_priority() -> bool {
    let try_it = || {
        let param = libc::sched_param { sched_priority: 50 };
        // SAFETY: `param` is valid, and 0 means the calling thread.
        unsafe { libc::sched_setscheduler(0, libc::SCHED_FIFO, &param) == 0 }
    };
    std::thread::spawn(try_it).join().unwrap()
}

/// A test that starts before could miss its first requests.
#[test]
fn a_test_is_not_ready_without_its_timer_thread() {
    let config = TestConfig {
        targets: vec!["http://mock.test/".into()],
        num_cores: 1,
        ..Default::default()
    };
    let (ready_tx, ready_rx) = flume::bounded(1);
    let (gate_tx, gate_rx) = flume::bounded::<()>(1);
    let test = std::thread::spawn(move || {
        let test = http_test(config, |_| Unused);
        test.ready_signal(ready_tx).start_gate(gate_rx).run()
    });
    ready_rx.recv_timeout(Duration::from_secs(30)).unwrap();

    let id = timer().expect("the timer thread runs");
    // SAFETY: these take no pointers.
    let (policy, nice) = unsafe {
        let nice = libc::getpriority(libc::PRIO_PROCESS, id as libc::id_t);
        (libc::sched_getscheduler(id), nice)
    };
    let elevated = policy == libc::SCHED_FIFO || nice == -20;
    assert!(elevated || !may_have_real_time_priority());

    // Without a start, it ends.
    drop(gate_tx);
    assert!(test.join().unwrap().is_err());
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while timer().is_some() {
        assert!(std::time::Instant::now() < deadline, "the timer is left");
        std::thread::sleep(Duration::from_millis(5));
    }
}
