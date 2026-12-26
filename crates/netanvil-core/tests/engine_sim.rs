//! The whole engine on one thread and a simulated clock.
//!
//! The thread of the test is the coordinator, as in every test of the engine.
//! Here it is on a simulated clock (`netanvil_clock::sim`), so the timer thread
//! and the workers that `GenericTestBuilder::run` starts are tasks of the same
//! thread, which run while the coordinator waits. Nothing depends on the machine
//! or on what else it does: a test takes as long as its code needs, and what it
//! counts is exact.

mod common;
mod model_target;

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use common::{http_test, run_test};
use model_target::{Target, TargetConfig, TargetStats};
use netanvil_clock::sim::Sim;
use netanvil_clock::{owned, thread};
use netanvil_core::WorkerCommand;
use netanvil_types::{
    ConnectionConfig, ExecutionResult, GenerateError, HoldCommand, HttpRequestSpec, RateConfig,
    RequestContext, RequestExecutor, RequestGenerator, TestConfig, TimingBreakdown,
};

/// The executor of `engine_behavior.rs`: success after a fixed time. It waits
/// with the clock of the engine.
struct MockExecutor {
    latency: Duration,
}

impl MockExecutor {
    fn instant() -> Self {
        Self::with_latency(Duration::from_micros(50))
    }

    fn with_latency(latency: Duration) -> Self {
        Self { latency }
    }
}

impl RequestExecutor for MockExecutor {
    type Spec = HttpRequestSpec;
    type PacketSource = netanvil_types::NoopPacketSource;

    async fn execute(&self, _spec: &HttpRequestSpec, context: &RequestContext) -> ExecutionResult {
        if self.latency > Duration::from_millis(1) {
            netanvil_clock::sleep(self.latency).await;
        }
        ExecutionResult {
            request_id: context.request_id,
            intended_time: context.intended_time,
            sent_time: context.sent_time,
            actual_time: context.actual_time,
            dispatch_time: context.dispatch_time,
            timing: TimingBreakdown {
                total: self.latency,
                ..Default::default()
            },
            status: Some(200),
            bytes_sent: 0,
            bytes_received: 256,
            response_size: 256,
            error: None,
            response_headers: None,
            response_body: None,
        }
    }
}

fn secs(secs: u64) -> Duration {
    Duration::from_secs(secs)
}

fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

// ---------------------------------------------------------------------------
// Tests of `engine_behavior.rs`, with their configuration. There they run on
// real threads and assert ranges. Here every number is the only possible one.
// ---------------------------------------------------------------------------

#[test]
fn engine_runs_constant_rate_test_with_correct_request_count() {
    let sim = Sim::start();
    let config = TestConfig {
        targets: vec!["http://mock.test/".into()],
        duration: secs(2),
        rate: RateConfig::Static { rps: 200.0 },
        cores: 2,
        control_interval: secs(1),
        connections: ConnectionConfig::default(),
        ..Default::default()
    };

    let result = run_test(config, |_| MockExecutor::instant()).unwrap();

    // 200 RPS * 2s. There: within 30 %.
    assert_eq!(result.total_requests, 400);
    assert_eq!(result.total_errors, 0, "{:?}", result.counts);
    // There: more than 100.
    assert_eq!(result.request_rate, 200.0);
    assert_eq!(result.duration, secs(2));
    // The last one of a worker is due one interval before the end.
    assert_eq!(result.last_sent, ms(1995));
    // No thread was ever late, and the test took no time.
    assert_eq!(result.saturation.scheduling_delay_max_ns, 0);
    assert_eq!(result.saturation.rate_achievement, 1.0);
    // Setup, start and end of the engine are on the same clock.
    assert_eq!(sim.elapsed(), ms(2025));
}

#[test]
fn engine_records_latency_percentiles() {
    let sim = Sim::start();
    let config = TestConfig {
        targets: vec!["http://mock.test/".into()],
        duration: secs(2),
        rate: RateConfig::Static { rps: 100.0 },
        cores: 1,
        control_interval: secs(1),
        connections: ConnectionConfig::default(),
        ..Default::default()
    };

    let result = run_test(config, |_| MockExecutor::with_latency(ms(5))).unwrap();

    assert_eq!(result.total_requests, 200);
    // The executor always takes 5 ms, and the histogram rounds to 3 digits.
    // There, the latency includes delays in the client, which depend on the
    // machine. Here there are none.
    let expected = Some(Duration::from_nanos(5_001_215));
    assert_eq!(result.service_time_p50, expected);
    assert_eq!(result.service_time_max, expected);
    assert_eq!(result.latency_p50, expected);
    assert_eq!(result.latency_max, expected);
    assert_eq!(sim.elapsed(), ms(2025));
}

/// Not only when the next window ends, which here is the end of the test.
#[test]
fn steps_take_effect_at_their_time() {
    let sim = Sim::start();
    let config = TestConfig {
        duration: secs(3),
        control_interval: secs(3),
        rate: RateConfig::Step {
            steps: vec![(secs(0), 50.0), (secs(1), 500.0), (secs(2), 50.0)],
        },
        ..one_second_at(1.0)
    };
    let result = run_test(config, |_| MockExecutor::instant()).unwrap();
    // Without the first change until the end there would be 150, and without the
    // second 1050. There: 400 to 800, because a change that is a tenth of a
    // second late, as on a busy machine, makes a difference of 45.
    assert_eq!(result.total_requests, 50 + 500 + 50);
    // That is also what is considered to have been due. There: 0.7 to 1.4.
    assert_eq!(result.saturation.rate_achievement, 1.0);
    assert_eq!(sim.elapsed(), ms(3025));
}

#[test]
fn commands_do_not_wait_for_the_end_of_a_window() {
    let sim = Sim::start();
    let config = TestConfig {
        duration: secs(60),
        control_interval: secs(60),
        ..one_second_at(0.0)
    };
    let (tx, rx) = flume::unbounded();
    let (ready_tx, ready_rx) = flume::bounded(1);
    // What is a thread of its own in `engine_behavior.rs`.
    let sender = thread::spawn_owned(
        "sender".into(),
        move || async move {
            owned::recv(&ready_rx).await.unwrap();
            for (rps, millis) in [(100.0, 1000), (0.0, 1000)] {
                tx.send(WorkerCommand::Hold(HoldCommand::Hold(rps)))
                    .unwrap();
                owned::sleep_until(netanvil_clock::now() + ms(millis)).await;
            }
            let (response_tx, response_rx) = flume::bounded(1);
            tx.send(WorkerCommand::ControllerInfo { response_tx })
                .unwrap();
            let answer = owned::recv_deadline(&response_rx, netanvil_clock::now() + secs(20)).await;
            tx.send(WorkerCommand::Stop).unwrap();
            answer.expect("nobody has answered");
        },
        |ended| ended.unwrap(),
    )
    .unwrap();
    let result = http_test(config, |_| MockExecutor::instant())
        .external_commands(rx)
        .ready_signal(ready_tx)
        .run()
        .unwrap();
    sender.join().unwrap();
    // One second at 100 per second. There: 80 to 110.
    assert_eq!(result.total_requests, 100);
    // The schedule starts 5 ms after the test is ready, which is when the
    // first command comes. So the rate changes 5 ms before a full second.
    assert_eq!(result.last_sent, ms(990));
    assert_eq!(result.duration, ms(1995));
    // There: less than 20 seconds, of a minute.
    assert_eq!(sim.elapsed(), ms(2020));
}

/// Calls a closure with the number of earlier calls.
struct FnGenerator<F> {
    calls: u64,
    call: F,
}

fn generator<F>(call: F) -> Box<FnGenerator<F>> {
    Box::new(FnGenerator { calls: 0, call })
}

impl<F: FnMut(u64) -> Result<(), GenerateError>> RequestGenerator for FnGenerator<F> {
    type Spec = HttpRequestSpec;

    fn generate(&mut self, _context: &RequestContext) -> Result<HttpRequestSpec, GenerateError> {
        self.calls += 1;
        (self.call)(self.calls - 1)?;
        Ok(HttpRequestSpec {
            method: http::Method::GET,
            url: "http://mock.test/".into(),
            ..Default::default()
        })
    }
}

fn one_second_at(rps: f64) -> TestConfig {
    TestConfig {
        targets: vec!["http://mock.test/".into()],
        duration: secs(1),
        control_interval: secs(1),
        rate: RateConfig::Static { rps },
        cores: 2,
        ..Default::default()
    }
}

fn an_hour_at(rps: f64) -> TestConfig {
    TestConfig {
        duration: secs(3600),
        ..one_second_at(rps)
    }
}

/// A worker that cannot keep up sends its requests long after the timer has
/// handed them over, whatever ends the test.
#[test]
fn a_late_worker_does_not_make_the_rate_look_higher() {
    let by_requests = TestConfig {
        max_requests: Some(20),
        ..an_hour_at(10_000.0)
    };
    let by_time = TestConfig {
        duration: ms(20),
        ..an_hour_at(1000.0)
    };
    for config in [by_requests, by_time] {
        let _sim = Sim::start();
        let config = TestConfig { cores: 1, ..config };
        let pause = ms(10);
        let result = http_test(config, |_| MockExecutor::instant())
            .generator_factory(Box::new(move |_| {
                generator(move |_| {
                    // There: `std::thread::sleep`. In a task of a simulation
                    // this means that its thread computes for so long.
                    netanvil_clock::blocking::sleep(pause);
                    Ok(())
                })
            }))
            .run()
            .unwrap();
        assert_eq!(result.total_requests, 20);
        // There: at least.
        assert_eq!(result.duration, 19 * pause);
    }
}

// ---------------------------------------------------------------------------
// A model of the target
// ---------------------------------------------------------------------------

/// Five minutes against a server that serves 200 requests per second, with one
/// minute of 300 in the middle.
#[test]
fn an_overloaded_target_refuses_what_it_cannot_serve() {
    let sim = Sim::start();
    let config = TestConfig {
        duration: secs(300),
        rate: RateConfig::Step {
            steps: vec![(secs(0), 100.0), (secs(120), 300.0), (secs(180), 100.0)],
        },
        cores: 4,
        ..one_second_at(1.0)
    };
    // Four at a time, 20 ms each.
    let target = Target::new(TargetConfig {
        places: 4,
        service_time: ms(20),
        queue: 50,
    });
    let windows = Rc::new(RefCell::new(Vec::new()));
    let seen = windows.clone();
    let executors = target.clone();
    let result = http_test(config, move |_| executors.executor())
        .on_window(move |window, _| {
            let counts = (window.total_requests(), window.total_errors());
            seen.borrow_mut().push(counts);
        })
        .run()
        .unwrap();

    // Every request that was due was sent, at its time.
    assert_eq!(result.total_requests, 100 * 120 + 300 * 60 + 100 * 120);
    assert_eq!(result.saturation.rate_achievement, 1.0);
    assert_eq!(result.saturation.scheduling_delay_max_ns, 0);
    assert_eq!(sim.elapsed(), secs(300) + ms(35));

    // In the minute of 300 per second, 100 are too many. The first 50 of them
    // wait, which takes half a second. After that, every third is refused.
    assert_eq!(result.rejected, 100 * 60 - 50);
    assert_eq!(result.total_errors, result.rejected);
    let stats = TargetStats {
        served: 42_000 - 5950,
        refused: 5950,
        most_waiting: 50,
    };
    assert_eq!(target.stats(), stats);
    // What the coordinator sees each second, in the middle of that minute.
    let windows = windows.borrow();
    assert_eq!(windows.len(), 300);
    assert!(windows[125..175].iter().all(|w| *w == (300, 100)));

    // Latencies are those of the requests that were served. Two thirds of them
    // found a free place, and took the 20 ms of the service.
    let fast = Some(Duration::from_nanos(20_004_863));
    assert_eq!(result.latency_p50, fast);
    assert_eq!(result.service_time_p50, fast);
    // The others had 50 before them, which takes 250 ms, and the rest of the
    // 5 ms after which the next place is free: 273 ms at most.
    let slow = Some(Duration::from_nanos(273_416_191));
    assert_eq!(result.latency_p90, slow);
    assert_eq!(result.latency_p99, slow);
    assert_eq!(result.latency_max, slow);
    // Nothing was added by the client.
    assert_eq!(result.service_time_max, result.latency_max);
}

// ---------------------------------------------------------------------------
// What a simulated clock cannot do for the engine.
// ---------------------------------------------------------------------------

/// The engine itself is the coordinator, which waits for its threads.
#[test]
#[should_panic(expected = "a test cannot be run by a task of a simulation")]
fn the_engine_is_not_run_by_the_event_loop_of_a_simulation() {
    let config = one_second_at(100.0);
    netanvil_clock::sim::run(async move {
        let _ = run_test(config, |_| MockExecutor::instant());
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
        let _ = run_test(config, |_| MockExecutor::instant());
    };
    let _runs = thread::spawn_owned("runs a test".into(), main, exited).unwrap();
    sim.advance(secs(2));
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
    let _ = run_test(config, |_| MockExecutor::instant());
}

/// The thread that polls would ask a server by the real clock.
#[test]
#[should_panic(expected = "`external_metrics` is polled on a thread of its own")]
fn a_simulated_test_does_not_poll_a_server_for_signals() {
    let sim = Sim::start();
    let config = TestConfig {
        external_metrics: Some(netanvil_types::MetricsSource {
            url: "http://127.0.0.1:9/stats".into(),
            field: "load".into(),
        }),
        ..one_second_at(100.0)
    };
    let _ = run_test(config, |_| MockExecutor::instant());
    unreachable!("the test ran until {:?}", sim.elapsed());
}
