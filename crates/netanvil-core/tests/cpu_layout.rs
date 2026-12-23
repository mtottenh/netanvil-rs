//! A layout that the user chose. Alone in its process, for which it applies.

mod common;

use std::time::Duration;

use common::run_test;
use netanvil_core::placement::{choose_layout, worker_count};
use netanvil_topology::{affinity, CpuId, Thread};
use netanvil_types::{
    ExecutionResult, HttpRequestSpec, NoopPacketSource, RequestContext, RequestExecutor, TestConfig,
};

struct NoRequests;

impl RequestExecutor for NoRequests {
    type Spec = HttpRequestSpec;
    type PacketSource = NoopPacketSource;

    async fn execute(&self, _: &HttpRequestSpec, _: &RequestContext) -> ExecutionResult {
        std::future::pending().await
    }
}

#[test]
fn threads_run_where_the_chosen_layout_says() {
    let allowed: Vec<_> = affinity(Thread::Current).unwrap().iter().collect();
    let unknown = CpuId(allowed.last().unwrap().0 + 1);
    let error = choose_layout(format!("timer={unknown}:workers=0").parse().unwrap());
    let error = error.unwrap_err().to_string();
    assert!(error.contains(&format!("CPU {unknown}")), "{error}");

    let [worker, timer, ..] = allowed[..] else {
        return; // one CPU cannot have a layout
    };
    // The other way round than by default.
    choose_layout(format!("timer={timer}:workers={worker}").parse().unwrap()).unwrap();
    assert_eq!(worker_count(0), 1);

    let config = |num_cores| TestConfig {
        targets: vec!["http://mock.test/".into()],
        duration: Duration::from_millis(300),
        num_cores,
        drain_timeout: Some(Duration::ZERO),
        ..Default::default()
    };
    let (tx, rx) = flume::unbounded();
    let result = run_test(config(1), move |_| {
        tx.send(affinity(Thread::Current).unwrap()).unwrap();
        NoRequests
    });
    result.unwrap();
    let used: Vec<_> = rx.try_iter().collect();
    assert_eq!(used, [[worker].into_iter().collect()]);

    let error = run_test(config(2), |_| NoRequests).unwrap_err();
    let error = error.to_string();
    assert!(error.contains("for 1 of 2 workers"), "{error}");

    // A test that fails while it is set up leaves workers behind, which still have
    // to finish that. The next one waits for their CPUs.
    let [_, _, third, ..] = allowed[..] else {
        return;
    };
    let layout = format!("timer={timer}:workers={worker},{third}");
    choose_layout(layout.parse().unwrap()).unwrap();
    for _ in 0..3 {
        let failed = run_test(config(2), |_| {
            if std::thread::current().name() == Some("netanvil-io-0") {
                panic!("broken");
            }
            std::thread::sleep(Duration::from_millis(200));
            NoRequests
        });
        let error = failed.unwrap_err().to_string();
        assert!(error.contains("broken"), "{error}");
        run_test(config(2), |_| NoRequests).unwrap();
    }
}
