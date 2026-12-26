//! What the engine cannot do on a simulated clock (`netanvil_clock::sim`), and
//! how a test learns that: with a panic that says what to do instead, where it
//! would otherwise wait forever or count what depends on the machine.

mod common;

use std::time::Duration;

use common::run_test;
use netanvil_clock::sim::Sim;
use netanvil_clock::thread;
use netanvil_types::{
    ExecutionResult, HttpRequestSpec, MetricsSource, RateConfig, RequestContext, RequestExecutor,
    TestConfig, TimingBreakdown,
};

/// Answers at once.
struct Instantly;

impl RequestExecutor for Instantly {
    type Spec = HttpRequestSpec;
    type PacketSource = netanvil_types::NoopPacketSource;

    async fn execute(&self, _spec: &HttpRequestSpec, context: &RequestContext) -> ExecutionResult {
        ExecutionResult {
            request_id: context.request_id,
            intended_time: context.intended_time,
            sent_time: context.sent_time,
            actual_time: context.actual_time,
            dispatch_time: context.dispatch_time,
            timing: TimingBreakdown::default(),
            status: Some(200),
            bytes_sent: 0,
            bytes_received: 0,
            response_size: 0,
            error: None,
            response_headers: None,
            response_body: None,
        }
    }
}

fn one_second_at(rps: f64) -> TestConfig {
    TestConfig {
        targets: vec!["http://mock.test/".into()],
        duration: Duration::from_secs(1),
        control_interval: Duration::from_secs(1),
        rate: RateConfig::Static { rps },
        cores: 2,
        ..Default::default()
    }
}

/// The engine itself is the coordinator, which waits for its threads.
#[test]
#[should_panic(expected = "a test cannot be run by a task of a simulation")]
fn the_engine_is_not_run_by_the_event_loop_of_a_simulation() {
    let config = one_second_at(100.0);
    netanvil_clock::sim::run(async move {
        let _ = run_test(config, |_| Instantly);
    });
}

#[test]
#[should_panic(expected = "a test cannot be run by a task of a simulation")]
fn the_engine_is_not_run_by_a_thread_that_was_started_on_a_simulated_clock() {
    let sim = Sim::start();
    let config = one_second_at(100.0);
    let exited = |ended: thread::Outcome<()>| {
        if let Err(panic) = ended {
            std::panic::resume_unwind(panic);
        }
    };
    let main = move || async move {
        let _ = run_test(config, |_| Instantly);
    };
    let _runs = thread::spawn_owned("runs a test".into(), main, exited).unwrap();
    sim.advance(Duration::from_secs(2));
}

/// With `cores: 0` the machine says how many workers there are.
#[test]
#[should_panic(expected = "`cores: 0` asks the machine how many workers to run")]
fn a_simulated_test_says_how_many_workers_it_wants() {
    let _sim = Sim::start();
    let config = TestConfig {
        cores: 0,
        ..one_second_at(100.0)
    };
    let _ = run_test(config, |_| Instantly);
}

/// The thread that polls would ask a server by the real clock.
#[test]
#[should_panic(expected = "`external_metrics` is polled on a thread of its own")]
fn a_simulated_test_does_not_poll_a_server_for_signals() {
    let sim = Sim::start();
    let config = TestConfig {
        external_metrics: Some(MetricsSource {
            url: "http://127.0.0.1:9/stats".into(),
            field: "load".into(),
        }),
        ..one_second_at(100.0)
    };
    let _ = run_test(config, |_| Instantly);
    unreachable!("the test ran until {:?}", sim.elapsed());
}

/// A timer that has more to hand out than it has time for never waits. On a
/// thread of its own that only keeps one CPU busy. Here nothing else could run.
#[test]
#[should_panic(expected = "`netanvil-timer` has spent 5s on looking at the clock, at 1µs a look \
                           (`Sim::read_cost`), without waiting for anything")]
fn a_timer_that_cannot_keep_up_does_not_keep_a_simulated_test_forever() {
    let _sim = Sim::start().read_cost(Duration::from_micros(1));
    let _ = run_test(one_second_at(5_000_000.0), |_| Instantly);
}
