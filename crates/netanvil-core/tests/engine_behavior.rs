//! Tests of the whole engine with mock executors.
//!
//! The thread of a test is the coordinator, as in every run of the engine. In
//! most tests it is on a simulated clock (`netanvil_clock::sim`), so the timer
//! thread and the workers that `GenericTestBuilder::run` starts are tasks of the
//! same thread, which run while the coordinator waits. Nothing depends on the
//! machine or on what else it does: a test takes as long as its code needs, and
//! what it counts and the times that it checks are exact. Only tests of what the
//! engine does with the machine are on the real clock: see the end of the file.

mod common;

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{http_test, run_test};
use netanvil_clock::sim::Sim;
use netanvil_clock::{owned, thread};
use netanvil_core::{TestResult, WorkerCommand, WorkersObserver, WorkersUpdate};
use netanvil_topology::{affinity, set_affinity, CpuSet, Thread};
use netanvil_types::{
    ClientSignal, EventRecorder, ExecutionResult, GenerateError, HoldCommand, HttpRequestSpec,
    NetAnvilError, RateConfig, RequestContext, RequestExecutor, RequestGenerator,
    SaturationAssessment, SaturationInfo, ServerSignal, TestConfig, TimingBreakdown,
};

/// As `START_LEAD` of the engine: the schedule starts this long after all
/// threads are ready. On a simulated clock they are ready at once.
const START_LEAD: Duration = Duration::from_millis(5);

/// What a worker takes to end when nothing is in flight any more: ten turns of
/// 2 ms, in which the kernel would close what its tasks had open.
const WORKER_EXIT: Duration = Duration::from_millis(20);

fn secs(secs: u64) -> Duration {
    Duration::from_secs(secs)
}

fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

// ---------------------------------------------------------------------------
// Mock executor: instant success with configurable latency
// ---------------------------------------------------------------------------

/// Waits with the clock of the engine, so it can be on a simulated one.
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

// ---------------------------------------------------------------------------
// Error executor: always fails
// ---------------------------------------------------------------------------

struct ErrorExecutor;

impl RequestExecutor for ErrorExecutor {
    type Spec = HttpRequestSpec;
    type PacketSource = netanvil_types::NoopPacketSource;

    async fn execute(&self, _spec: &HttpRequestSpec, context: &RequestContext) -> ExecutionResult {
        ExecutionResult {
            request_id: context.request_id,
            intended_time: context.intended_time,
            sent_time: context.sent_time,
            actual_time: context.actual_time,
            dispatch_time: context.dispatch_time,
            timing: TimingBreakdown {
                total: Duration::from_micros(50),
                ..Default::default()
            },
            status: Some(500),
            bytes_sent: 0,
            bytes_received: 0,
            response_size: 0,
            error: Some(netanvil_types::ExecutionError::Http(
                "500 Internal Server Error".into(),
            )),
            response_headers: None,
            response_body: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Recording executor: notes the core and ID of every request
// ---------------------------------------------------------------------------

struct RecordingExecutor(Arc<Mutex<Vec<(usize, u64)>>>);

impl RequestExecutor for RecordingExecutor {
    type Spec = HttpRequestSpec;
    type PacketSource = netanvil_types::NoopPacketSource;

    async fn execute(&self, spec: &HttpRequestSpec, context: &RequestContext) -> ExecutionResult {
        let request = (context.core_id, context.request_id);
        self.0.lock().unwrap().push(request);
        MockExecutor::instant().execute(spec, context).await
    }
}

// ---------------------------------------------------------------------------
// Engine integration tests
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
        ..Default::default()
    };

    let result = run_test(config, |_| MockExecutor::instant()).unwrap();

    assert_eq!(result.total_requests, 200 * 2);
    assert_eq!(result.total_errors, 0, "{:?}", result.counts);
    assert_eq!(result.request_rate, 200.0);
    assert_eq!(result.duration, secs(2));
    // The last one of a worker is due one interval before the end.
    assert_eq!(result.last_sent, ms(1995));
    // No thread was ever late.
    assert_eq!(result.saturation.scheduling_delay_max_ns, 0);
    assert_eq!(result.saturation.rate_achievement, 1.0);
    assert_eq!(sim.elapsed(), START_LEAD + secs(2) + WORKER_EXIT);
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
        ..Default::default()
    };

    let result = run_test(config, |_| MockExecutor::with_latency(ms(5))).unwrap();

    assert_eq!(result.total_requests, 200);
    // The executor always takes 5 ms, and the histogram rounds to 3 digits.
    // Nothing is added by the client, whose delays depend on the machine.
    let expected = Some(Duration::from_nanos(5_001_215));
    assert_eq!(result.service_time_p50, expected);
    assert_eq!(result.service_time_max, expected);
    assert_eq!(result.latency_p50, expected);
    assert_eq!(result.latency_max, expected);
    // The last request is due 10 ms before the end, and answered in time.
    assert_eq!(sim.elapsed(), START_LEAD + secs(2) + WORKER_EXIT);
}

#[test]
fn engine_tracks_errors() {
    let sim = Sim::start();
    let config = TestConfig {
        targets: vec!["http://mock.test/".into()],
        duration: secs(3),
        rate: RateConfig::Static { rps: 100.0 },
        cores: 1,
        control_interval: secs(1),
        ..Default::default()
    };

    let result = run_test(config, |_| ErrorExecutor).unwrap();

    assert_eq!(result.total_requests, 300);
    assert_eq!(result.total_errors, 300, "{:?}", result.counts);
    assert_eq!(result.error_rate, Some(1.0));
    // Nothing that failed has a latency.
    assert_eq!((result.latency_p99, result.service_time_max), (None, None));
    assert_eq!(sim.elapsed(), START_LEAD + secs(3) + WORKER_EXIT);
}

#[test]
fn engine_scales_across_cores() {
    // The same rate with 1 core and with 4.
    for cores in [1, 4] {
        let sim = Sim::start();
        let config = TestConfig {
            targets: vec!["http://mock.test/".into()],
            duration: secs(2),
            rate: RateConfig::Static { rps: 200.0 },
            cores,
            control_interval: secs(1),
            ..Default::default()
        };

        let result = run_test(config, |_| MockExecutor::instant()).unwrap();

        assert_eq!(result.total_requests, 400, "cores={cores}");
        assert_eq!(result.workers, cores);
        // The workers take turns, so the last request is as late with any number.
        assert_eq!(result.last_sent, ms(1995), "cores={cores}");
        assert_eq!(sim.elapsed(), START_LEAD + secs(2) + WORKER_EXIT);
    }
}

#[test]
fn engine_step_rate_changes_throughput() {
    let sim = Sim::start();
    let config = TestConfig {
        targets: vec!["http://mock.test/".into()],
        duration: secs(4),
        rate: RateConfig::Step {
            steps: vec![(secs(0), 100.0), (secs(2), 400.0)],
        },
        cores: 2,
        control_interval: secs(1),
        ..Default::default()
    };

    let result = run_test(config, |_| MockExecutor::instant()).unwrap();

    // 2s at 100 RPS + 2s at 400 RPS.
    assert_eq!(result.total_requests, 2 * 100 + 2 * 400);
    assert_eq!(result.saturation.rate_achievement, 1.0);
    assert_eq!(sim.elapsed(), START_LEAD + secs(4) + WORKER_EXIT);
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
    // second 1050.
    assert_eq!(result.total_requests, 50 + 500 + 50);
    // That is also what is considered to have been due.
    assert_eq!(result.saturation.rate_achievement, 1.0);
    assert_eq!(sim.elapsed(), START_LEAD + secs(3) + WORKER_EXIT);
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
    // What would be a thread of its own is a task of this one, like the threads
    // of the engine.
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
    // One second at 100 per second.
    assert_eq!(result.total_requests, 100);
    // The first command comes when the test is ready, 5 ms before the schedule
    // starts. So the rate changes after 995 ms of it, 5 ms after a request.
    assert_eq!(result.last_sent, ms(990));
    assert_eq!(result.duration, secs(2) - START_LEAD);
    // Of a minute.
    assert_eq!(sim.elapsed(), secs(2) + WORKER_EXIT);
}

// ---------------------------------------------------------------------------
// Shutdown accounting
// ---------------------------------------------------------------------------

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

#[test]
fn requests_in_flight_at_the_end_are_part_of_the_result() {
    let sim = Sim::start();
    // Half of the requests are still running when the last one is sent.
    let result = run_test(one_second_at(100.0), |_| {
        MockExecutor::with_latency(ms(500))
    })
    .unwrap();
    assert_eq!(result.total_requests, 100);
    assert_eq!(result.abandoned_requests, 0);
    // The wait for the last responses does not dilute the rate.
    assert_eq!(result.duration, secs(1));
    assert_eq!(result.request_rate, 100.0);
    // The last request is due 10 ms before the end.
    assert_eq!(result.last_sent, ms(990));
    assert_eq!(sim.elapsed(), START_LEAD + ms(990 + 500) + WORKER_EXIT);
}

#[test]
fn unfinished_requests_are_reported_as_abandoned() {
    let sim = Sim::start();
    let config = TestConfig {
        drain_timeout: Some(ms(100)),
        ..one_second_at(100.0)
    };
    let result = run_test(config, |_| MockExecutor::with_latency(secs(3600))).unwrap();
    assert_eq!(result.total_requests, 0);
    assert_eq!(result.abandoned_requests, 100);
    assert_eq!(sim.elapsed(), START_LEAD + secs(1) + ms(100) + WORKER_EXIT);
}

/// On which core requests were started, when, and when they were due.
type Starts = Vec<(usize, Instant, Instant)>;

/// Records the requests that are started, whatever becomes of them.
struct StartRecorder {
    inner: MockExecutor,
    starts: Arc<Mutex<Starts>>,
}

impl RequestExecutor for StartRecorder {
    type Spec = HttpRequestSpec;
    type PacketSource = netanvil_types::NoopPacketSource;

    async fn execute(&self, spec: &HttpRequestSpec, context: &RequestContext) -> ExecutionResult {
        let start = (
            context.core_id,
            netanvil_clock::now(),
            context.intended_time,
        );
        self.starts.lock().unwrap().push(start);
        self.inner.execute(spec, context).await
    }
}

#[test]
fn only_an_immediate_stop_ends_the_wait_for_unfinished_requests() {
    for (commands, latency, waits) in [
        // A leader repeats a stop if it gets no answer.
        (vec![WorkerCommand::Stop, WorkerCommand::Stop], 2, true),
        (
            vec![WorkerCommand::Stop, WorkerCommand::StopNow],
            3600,
            false,
        ),
        // While requests are being sent.
        (vec![WorkerCommand::StopNow], 3600, false),
    ] {
        let sim = Sim::start();
        let config = TestConfig {
            drain_timeout: Some(secs(3600)),
            ..an_hour_at(100.0)
        };
        let (tx, rx) = flume::unbounded();
        let last = ms(500) * commands.len() as u32;
        for (i, command) in commands.into_iter().enumerate() {
            let tx = tx.clone();
            sim.at(ms(500) * (i as u32 + 1), move || tx.send(command).unwrap());
        }
        drop(tx);
        let starts = Arc::new(Mutex::new(Vec::new()));
        let recorded = starts.clone();
        let result = http_test(config, move |_| StartRecorder {
            inner: MockExecutor::with_latency(secs(latency)),
            starts: recorded.clone(),
        })
        .external_commands(rx)
        .run()
        .unwrap();
        assert!(result.incomplete.is_some());
        // The first command ends the sending.
        let sending = ms(500) - START_LEAD;
        assert_eq!(result.duration, sending);
        assert_eq!(result.saturation.backpressure_drops, 0);
        // Nothing was left out before: every 10 ms one, in turns, on time.
        let first = sim.started() + START_LEAD;
        let due = (0..50).map(|n| first + ms(10) * n);
        let expected: Starts = due.map(|due| (0, due, due)).collect();
        let expected: Starts = (expected.into_iter().enumerate())
            .map(|(n, (_, at, due))| (n % 2, at, due))
            .collect();
        let starts = std::mem::take(&mut *starts.lock().unwrap());
        assert_eq!(starts, expected);
        let (finished, abandoned) = (result.total_requests, result.abandoned_requests);
        assert_eq!((finished, abandoned), if waits { (50, 0) } else { (0, 50) });
        // Without an immediate stop, until the last one is answered.
        let ended = match waits {
            true => START_LEAD + ms(490) + secs(latency),
            false => last,
        };
        assert_eq!(sim.elapsed(), ended + WORKER_EXIT);
    }
}

#[test]
fn drops_at_the_in_flight_limit_are_part_of_the_result() {
    let sim = Sim::start();
    let mut config = one_second_at(100.0);
    config.max_in_flight = 5.into();
    let result = run_test(config, |_| MockExecutor::with_latency(ms(1500))).unwrap();
    // Nothing completes while requests are being sent.
    assert_eq!(result.total_requests, 10);
    assert_eq!(result.saturation.in_flight_drops, 90);
    assert_eq!(result.saturation.rate_achievement, 0.1);
    assert_eq!(result.saturation.in_flight_capacity, 10);
    assert_eq!(sim.elapsed(), START_LEAD + ms(90 + 1500) + WORKER_EXIT);
}

/// Whoever connects commands only to look at a test, or to stop it, must not
/// change how it runs.
#[test]
fn commands_only_raise_the_in_flight_limit_if_they_may_raise_the_rate() {
    let _sim = Sim::start();
    let limit = |keep: bool| {
        let (_tx, rx) = flume::unbounded();
        let test = http_test(one_second_at(100.0), |_| MockExecutor::instant());
        let test = test.external_commands(rx);
        let test = if keep {
            test.keep_in_flight_limit()
        } else {
            test
        };
        test.run().unwrap().saturation.in_flight_capacity
    };
    let without_commands = run_test(one_second_at(100.0), |_| MockExecutor::instant()).unwrap();
    let planned = without_commands.saturation.in_flight_capacity;
    assert_eq!(limit(true), planned);
    assert!(limit(false) > planned);
}

struct Watching(Arc<Mutex<Vec<Vec<u64>>>>);

impl WorkersObserver for Watching {
    fn is_interested(&self) -> bool {
        true
    }

    fn update(&mut self, update: &WorkersUpdate) {
        let requests = update.workers.iter().map(|w| w.counts.requests).collect();
        self.0.lock().unwrap().push(requests);
    }
}

#[test]
fn an_observer_sees_what_each_worker_does() {
    let _sim = Sim::start();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let config = TestConfig {
        duration: secs(2),
        ..one_second_at(100.0)
    };
    let test = http_test(config, |_| MockExecutor::instant());
    let test = test.watch_workers(Box::new(Watching(seen.clone())));
    let result = test.run().unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2, "{seen:?}");
    let sums = seen.iter().fold([0, 0], |[a, b], w| [a + w[0], b + w[1]]);
    // Both have an equal part. What they report after the last tick is missing.
    let total = result.total_requests;
    assert_eq!(total, 200);
    assert!(sums.iter().all(|sum| *sum <= total / 2), "{seen:?} {total}");
    assert!(sums.iter().all(|sum| *sum > 0), "{seen:?}");
}

// ---------------------------------------------------------------------------
// Start and failure handling
// ---------------------------------------------------------------------------

#[test]
fn worker_setup_time_is_not_measured_as_latency() {
    let sim = Sim::start();
    let result = run_test(one_second_at(100.0), |_| {
        // The thread of the worker computes for so long.
        netanvil_clock::blocking::sleep(secs(2));
        MockExecutor::instant()
    })
    .unwrap();
    assert_eq!(result.total_requests, 100);
    // What the executor says, as the histogram has it.
    assert_eq!(result.latency_max, Some(Duration::from_nanos(50_015)));
    assert_eq!(result.saturation.scheduling_delay_max_ns, 0);
    // The schedule only starts when the workers are ready.
    assert_eq!(sim.elapsed(), secs(2) + START_LEAD + secs(1) + WORKER_EXIT);
}

/// Generates requests, then panics.
struct PanickingGenerator(u32);

impl RequestGenerator for PanickingGenerator {
    type Spec = HttpRequestSpec;

    fn generate(&mut self, _context: &RequestContext) -> Result<HttpRequestSpec, GenerateError> {
        self.0 = self.0.checked_sub(1).expect("deliberate panic");
        Ok(HttpRequestSpec {
            method: http::Method::GET,
            url: "http://mock.test/".into(),
            ..Default::default()
        })
    }
}

fn an_hour_at(rps: f64) -> TestConfig {
    TestConfig {
        duration: secs(3600),
        ..one_second_at(rps)
    }
}

#[test]
fn a_panicking_worker_fails_the_test_promptly() {
    let sim = Sim::start();
    // Requests of the healthy worker never finish, and must not be waited for.
    let error = http_test(an_hour_at(100.0), |_| {
        MockExecutor::with_latency(secs(3600))
    })
    .generator_factory(Box::new(|core_id| {
        let requests = if core_id == 0 { 3 } else { u32::MAX };
        Box::new(PanickingGenerator(requests))
    }))
    .run()
    .unwrap_err();
    assert!(matches!(error, NetAnvilError::Engine(_)), "{error}");
    assert!(error.to_string().contains("deliberate panic"), "{error}");
    // The fourth request of the first worker is due after three of its
    // intervals of 20 ms.
    assert_eq!(sim.elapsed(), START_LEAD + ms(60) + 2 * WORKER_EXIT);
}

#[test]
fn a_panicking_factory_fails_the_test() {
    let sim = Sim::start();
    let error = http_test(an_hour_at(100.0), |_| MockExecutor::instant())
        .generator_factory(Box::new(|core_id| {
            assert_ne!(core_id, 1, "deliberate panic");
            Box::new(PanickingGenerator(u32::MAX))
        }))
        .run()
        .unwrap_err();
    assert!(matches!(error, NetAnvilError::Engine(_)), "{error}");
    assert_eq!(sim.elapsed(), Duration::ZERO);
}

/// It can be that of a plugin, or have what the target sent.
#[test]
fn the_error_of_a_failed_test_is_one_line_of_the_log() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || Written(writer.clone()))
        .finish();
    let test = http_test(an_hour_at(100.0), |_| MockExecutor::instant()).generator_factory(
        Box::new(|_| generator(|_| panic!("deliberate \x1b[31mX\nFORGED"))),
    );
    // The control loop runs on this thread.
    let error = tracing::subscriber::with_default(subscriber, || test.run().unwrap_err());
    assert!(error.to_string().contains("\nFORGED"), "{error}");
    let log = String::from_utf8(log.lock().unwrap().clone()).unwrap();
    let mut lines = log.lines().filter(|line| line.contains("FORGED"));
    let line = lines.next().expect(&log);
    assert!(
        line.contains("test failed, stopping all threads")
            && line.contains(r"deliberate \u{1b}[31mX\nFORGED"),
        "{line:?}"
    );
    assert_eq!(lines.next(), None);
}

struct Written(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Written {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn invalid_rates_are_rejected_before_anything_starts() {
    let sim = Sim::start();
    for rps in [f64::NAN, f64::INFINITY, -1.0] {
        let error = run_test(an_hour_at(rps), |_| -> MockExecutor {
            unreachable!("no worker may start")
        })
        .unwrap_err();
        assert!(matches!(error, NetAnvilError::Config(_)), "{error}");
        assert_eq!(sim.actors(), 0);
    }
    assert_eq!(sim.elapsed(), Duration::ZERO);
}

/// What ends them is the same on real threads, see
/// `threads_end_if_the_calling_thread_panics`. Here it is known when.
#[test]
fn threads_end_one_closing_turn_after_the_calling_thread_panics() {
    let sim = Sim::start();
    let alive = Arc::new(());
    let in_factory = alive.clone();
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        http_test(an_hour_at(100.0), move |_| {
            let _ = &in_factory;
            MockExecutor::instant()
        })
        .on_progress(|_| panic!("deliberate panic"))
        .run()
    }));
    assert!(outcome.is_err());
    // At the first tick.
    assert_eq!(sim.elapsed(), START_LEAD + secs(1));
    assert_eq!((sim.actors(), Arc::strong_count(&alive)), (3, 2));
    // The factory is dropped together with the last worker thread.
    sim.advance(WORKER_EXIT);
    assert_eq!((sim.actors(), Arc::strong_count(&alive)), (0, 1));
}

#[test]
fn a_stop_during_setup_is_honoured_at_once() {
    let sim = Sim::start();
    let (tx, rx) = flume::unbounded();
    tx.send(WorkerCommand::Stop).unwrap();
    let error = http_test(an_hour_at(100.0), |_| {
        netanvil_clock::blocking::sleep(secs(10));
        MockExecutor::instant()
    })
    .external_commands(rx)
    .run()
    .unwrap_err();
    assert!(error.to_string().contains("stopped"), "{error}");
    assert_eq!(sim.elapsed(), Duration::ZERO);
}

/// Counts what it executes.
struct Counted(Arc<AtomicU64>);

impl RequestExecutor for Counted {
    type Spec = HttpRequestSpec;
    type PacketSource = netanvil_types::NoopPacketSource;

    async fn execute(&self, spec: &HttpRequestSpec, context: &RequestContext) -> ExecutionResult {
        self.0.fetch_add(1, Ordering::Relaxed);
        MockExecutor::instant().execute(spec, context).await
    }
}

#[test]
fn a_test_nobody_waits_for_is_not_started() {
    let sim = Sim::start();
    let (ready_tx, ready_rx) = flume::bounded(1);
    drop(ready_rx);
    let sent = Arc::new(AtomicU64::new(0));
    let count = sent.clone();
    let error = http_test(an_hour_at(100.0), move |_| Counted(count.clone()))
        .ready_signal(ready_tx)
        .run()
        .unwrap_err();
    assert!(matches!(error, NetAnvilError::Engine(_)), "{error}");
    assert_eq!(sim.elapsed(), Duration::ZERO);
    // Nor is anything sent while its threads end.
    sim.advance(secs(1));
    assert_eq!((sim.actors(), sent.load(Ordering::Relaxed)), (0, 0));
}

/// All commands that change the rate without a look at measurements, with the
/// longest control interval that there is.
#[test]
fn commands_that_change_the_rate_do_not_wait_for_the_end_of_a_window() {
    use serde_json::json;
    let hold = |rps| Some(WorkerCommand::Hold(HoldCommand::Hold(rps)));
    let release = || Some(WorkerCommand::Hold(HoldCommand::Release));
    let adaptive = |initial_rps: f64| {
        let config = json!({ "type": "Adaptive",
            "bounds": { "min_rps": 2.0, "max_rps": 1000.0 },
            "initial_rps": initial_rps,
            "constraints": [],
        });
        serde_json::from_value(config).unwrap()
    };
    let steps = vec![(Duration::ZERO, 2.0), (secs(3000), 500.0)];
    // Each command makes a slow rate fast, or a fast one slow. With it is the
    // number of requests in the 300 ms after it: 150 at 500 per second and none
    // at 2 per second, with two exceptions. The first command comes when the
    // test is ready, 5 ms before the schedule starts, and the first request is
    // due at that start at any rate. And a worker goes on with the part of its
    // interval that was left: after the first 295 ms at the fast rate a quarter
    // for one of them, which is 250 ms at the slow rate.
    let tests = [
        (
            RateConfig::Static { rps: 2.0 },
            vec![
                ("a hold", hold(500.0), json!({}), 148),
                ("the end of a hold", release(), json!({}), 1),
                ("set_rate", None, json!({ "rps": 500.0 }), 150),
                ("a pause", hold(0.0), json!({}), 0),
                ("the end of a pause", release(), json!({}), 150),
                ("set_rate", None, json!({ "rps": 2.0 }), 0),
            ],
        ),
        (
            RateConfig::Step { steps },
            vec![
                ("jump_to_step", None, json!({ "step_index": 1 }), 148),
                ("jump_to_step", None, json!({ "step_index": 0 }), 1),
                ("set_step_rps", None, json!({ "rps": 500.0 }), 150),
                ("a pause", hold(0.0), json!({}), 0),
                ("the end of a pause", release(), json!({}), 150),
            ],
        ),
        (
            adaptive(2.0),
            vec![
                ("set_min_rps", None, json!({ "min_rps": 500.0 }), 148),
                ("a pause", hold(0.0), json!({}), 0),
                // It goes on from the held rate, but within its bounds.
                ("the end of a pause", release(), json!({}), 150),
            ],
        ),
        (
            adaptive(500.0),
            vec![("set_max_rps", None, json!({ "max_rps": 2.0 }), 1)],
        ),
    ];
    for (rate, commands) in tests {
        let sim = Sim::start();
        let config = TestConfig {
            rate,
            control_interval: secs(60),
            ..an_hour_at(2.0)
        };
        let sent = Arc::new(AtomicU64::new(0));
        let count = sent.clone();
        let (tx, rx) = flume::unbounded();
        let (ready_tx, ready_rx) = flume::bounded(1);
        let expected: Vec<_> = (commands.iter())
            .map(|(name, _, _, requests)| (*name, *requests))
            .collect();
        let (seen_tx, seen_rx) = flume::bounded(1);
        // Who gives the commands is a task beside the threads of the engine.
        let user = thread::spawn_owned(
            "user".into(),
            move || async move {
                owned::recv(&ready_rx).await.unwrap();
                let mut seen = Vec::new();
                for (name, command, params, _) in commands {
                    match command {
                        Some(command) => tx.send(command).unwrap(),
                        None => {
                            let (response_tx, response_rx) = flume::bounded(1);
                            let command = WorkerCommand::ControllerUpdate {
                                action: name.into(),
                                params,
                                response_tx,
                            };
                            tx.send(command).unwrap();
                            owned::recv(&response_rx).await.unwrap().unwrap();
                        }
                    }
                    let before = sent.load(Ordering::Relaxed);
                    owned::sleep_until(netanvil_clock::now() + ms(300)).await;
                    seen.push((name, sent.load(Ordering::Relaxed) - before));
                }
                tx.send(WorkerCommand::Stop).unwrap();
                seen
            },
            move |ended| seen_tx.send(ended.unwrap()).unwrap(),
        )
        .unwrap();
        http_test(config, move |_| Counted(count.clone()))
            .external_commands(rx)
            .ready_signal(ready_tx)
            .run()
            .unwrap();
        user.join().unwrap();
        assert_eq!(seen_rx.try_recv().unwrap(), expected);
        assert_eq!(sim.elapsed(), ms(300) * expected.len() as u32 + WORKER_EXIT);
    }
}

#[test]
fn commands_sent_during_setup_take_effect() {
    let sim = Sim::start();
    let (tx, rx) = flume::unbounded();
    tx.send(WorkerCommand::Hold(HoldCommand::Hold(0.0)))
        .unwrap();
    let targets = Rc::new(RefCell::new(Vec::new()));
    let seen = targets.clone();
    let result = http_test(one_second_at(100.0), |_| MockExecutor::instant())
        .external_commands(rx)
        .on_progress(move |progress| seen.borrow_mut().push(progress.target_rps))
        .run()
        .unwrap();
    assert_eq!(*targets.borrow(), [0.0]);
    assert_eq!(result.total_requests, 0);
    assert_eq!(sim.elapsed(), START_LEAD + secs(1) + WORKER_EXIT);
}

/// Like on an agent, which gets its rate from the leader.
#[test]
fn a_rate_that_was_held_before_the_start_applies_from_the_start() {
    let sim = Sim::start();
    let (tx, rx) = flume::unbounded();
    tx.send(WorkerCommand::Hold(HoldCommand::Hold(100.0)))
        .unwrap();
    let result = http_test(one_second_at(0.0), |_| MockExecutor::instant())
        .external_commands(rx)
        .run()
        .unwrap();
    assert_eq!(result.total_requests, 100);
    assert_eq!(result.saturation.backpressure_drops, 0);
    assert_eq!(sim.elapsed(), START_LEAD + secs(1) + WORKER_EXIT);
    let note = "somebody held the rate at 100 requests/s for ";
    assert_held(&result, note, 0.9);
}

/// The result begins with this note, and then says for how many seconds.
fn assert_held(result: &TestResult, note: &str, at_least: f64) {
    let notes = result.judge(&[]).notes;
    let time = notes[0]
        .strip_prefix(note)
        .and_then(|time| time.split(' ').next());
    let time: f64 = time.unwrap_or_else(|| panic!("{notes:?}")).parse().unwrap();
    assert!((at_least..60.0).contains(&time), "{notes:?}");
}

// ---------------------------------------------------------------------------
// Warmup
// ---------------------------------------------------------------------------

#[test]
fn warmup_is_neither_in_the_counts_nor_in_the_rate() {
    let sim = Sim::start();
    let config = TestConfig {
        duration: secs(2),
        warmup: Some(secs(1)),
        ..one_second_at(100.0)
    };
    // Requests started during the warmup complete after it.
    let result = run_test(config, |_| MockExecutor::with_latency(ms(300))).unwrap();
    assert_eq!(result.total_requests, 100);
    assert_eq!(result.duration, secs(1));
    assert_eq!(result.request_rate, 100.0);
    assert_eq!(result.last_sent, ms(990));
    assert_eq!(sim.elapsed(), START_LEAD + ms(1990 + 300) + WORKER_EXIT);
}

#[test]
fn a_warmup_as_long_as_the_test_is_rejected() {
    let sim = Sim::start();
    let config = TestConfig {
        warmup: Some(secs(1)),
        ..one_second_at(100.0)
    };
    let error = run_test(config, |_| MockExecutor::instant()).unwrap_err();
    assert!(matches!(error, NetAnvilError::Config(_)), "{error}");
    assert_eq!((sim.actors(), sim.elapsed()), (0, Duration::ZERO));
}

// ---------------------------------------------------------------------------
// Limits
// ---------------------------------------------------------------------------

#[test]
fn a_limited_number_of_requests_is_exact() {
    let config = |rps| TestConfig {
        max_requests: Some(50),
        cores: 2,
        ..an_hour_at(rps)
    };
    let sim = Sim::start();
    // All of them are due long before the coordinator hears of the first one.
    let result = run_test(config(1000.0), |_| MockExecutor::instant()).unwrap();
    assert_eq!(result.total_requests, 50);
    // The time in which nothing was sent any more does not count.
    assert_eq!(result.duration, ms(50));
    assert_eq!(result.request_rate, 1000.0);
    assert_eq!(result.saturation.rate_achievement, 1.0);
    assert_eq!(sim.elapsed(), START_LEAD + ms(100) + WORKER_EXIT);
    drop(sim);

    // The warmup is not part of the 50.
    let sim = Sim::start();
    let warmup = TestConfig {
        warmup: Some(ms(300)),
        ..config(1000.0)
    };
    let result = run_test(warmup, |_| MockExecutor::instant()).unwrap();
    assert_eq!(result.total_requests, 50);
    assert_eq!(result.duration, ms(50));
    assert_eq!(sim.elapsed(), START_LEAD + ms(400) + WORKER_EXIT);
}

/// Merging one takes long, and a limit does not need it.
#[test]
fn limits_do_not_cause_more_snapshots() {
    let sim = Sim::start();
    let merged = Rc::new(Cell::new(0));
    let seen = merged.clone();
    let config = TestConfig {
        max_requests: Some(1_000_000),
        cores: 1,
        ..one_second_at(100.0)
    };
    http_test(config, |_| MockExecutor::instant())
        .on_window(move |window, _| seen.set(seen.get() + window.source_count()))
        .run()
        .unwrap();
    // Two on time, one when the sending ends and the last one of the worker.
    // With one for each check of the limit there would be ten more.
    assert_eq!(merged.get(), 4);
    assert_eq!(sim.elapsed(), START_LEAD + secs(1) + WORKER_EXIT);
}

/// The last request belongs to the time until the next one would be due.
#[test]
fn a_few_requests_have_the_rate_at_which_they_were_sent() {
    let config = |duration| TestConfig {
        max_requests: Some(3),
        duration,
        ..an_hour_at(4.0)
    };
    let sim = Sim::start();
    let result = run_test(config(secs(3600)), |_| MockExecutor::instant()).unwrap();
    assert_eq!(result.total_requests, 3);
    assert_eq!(result.duration, ms(750));
    assert_eq!(result.last_sent, ms(500));
    assert_eq!(result.request_rate, 4.0);
    assert_eq!(result.saturation.rate_achievement, 1.0);
    drop(sim);

    // Not longer than the test could have been.
    let _sim = Sim::start();
    let duration = ms(600);
    let result = run_test(config(duration), |_| MockExecutor::instant()).unwrap();
    assert_eq!(result.total_requests, 3);
    assert_eq!(result.duration, duration);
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
                    // The thread of the worker computes for so long.
                    netanvil_clock::blocking::sleep(pause);
                    Ok(())
                })
            }))
            .run()
            .unwrap();
        assert_eq!(result.total_requests, 20);
        assert_eq!(result.duration, 19 * pause);
    }
}

/// A request that could not be generated is not one of them.
#[test]
fn a_limited_number_of_requests_does_not_include_generator_errors() {
    let sim = Sim::start();
    let config = TestConfig {
        max_requests: Some(50),
        cores: 1,
        // Would end the test without them, too, but with fewer requests.
        duration: secs(5),
        ..an_hour_at(1000.0)
    };
    let result = http_test(config, |_| MockExecutor::instant())
        .generator_factory(Box::new(|_| {
            generator(|n| match n % 2 {
                0 => Err(GenerateError("deliberate".into())),
                _ => Ok(()),
            })
        }))
        .run()
        .unwrap();
    assert_eq!(result.total_requests, 50);
    assert_eq!(result.generator_errors, 50);
    // Every other millisecond one, so the last of them after 99 ms.
    assert_eq!(result.last_sent, ms(99));
    assert_eq!(result.duration, ms(100));
    // The coordinator checks the limit every 100 ms, with what the worker has
    // counted 10 ms before: 45 the first time.
    assert_eq!(sim.elapsed(), START_LEAD + ms(200) + WORKER_EXIT);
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

#[test]
fn requests_that_were_not_sent_are_replaced_at_once() {
    let sim = Sim::start();
    let config = TestConfig {
        max_requests: Some(50),
        max_in_flight: 2.into(),
        ..an_hour_at(10_000.0)
    };
    // 400 per second are possible: two at a time for each worker.
    let latency = ms(10);
    let result = run_test(config, move |_| MockExecutor::with_latency(latency)).unwrap();
    assert_eq!(result.total_requests, 50);
    // Four are sent every 10 ms, so the last two could be sent after 120 ms. The
    // timer hands out a request up to 1 ms before it is due, and near the end
    // only the few that are still allowed. A place that becomes free is taken
    // by the next one that it hands out after one of those has come back.
    assert_eq!(result.last_sent, Duration::from_micros(120_800));
    // Until the next one would have been due, which is of the other worker.
    assert_eq!(result.duration, Duration::from_micros(120_900));
    // Of the 1159 others that were due until then, the workers gave these back.
    // The timer left out the rest while none was allowed.
    assert_eq!(result.saturation.in_flight_drops, 1040);
    // The coordinator hears of the 50 answers at its second check of the limit.
    assert_eq!(sim.elapsed(), START_LEAD + ms(200) + WORKER_EXIT);
}

// ---------------------------------------------------------------------------
// Recording failures
// ---------------------------------------------------------------------------

struct PanickingRecorder;

impl EventRecorder for PanickingRecorder {
    fn record(&self, _result: &ExecutionResult, _warmup: bool) {
        panic!("deliberate panic");
    }
    fn flush(&self) {}
}

#[test]
fn a_panicking_event_recorder_fails_the_test() {
    let sim = Sim::start();
    let error = http_test(an_hour_at(100.0), |_| MockExecutor::instant())
        .event_recorder_factory(Box::new(|_| Box::new(PanickingRecorder)))
        .run()
        .unwrap_err();
    assert!(error.to_string().contains("deliberate panic"), "{error}");
    // Each worker fails with its first request. That of the second one is due
    // half an interval after the start.
    assert_eq!(sim.elapsed(), START_LEAD + ms(10) + WORKER_EXIT);
}

/// Loses every other record.
#[derive(Default)]
struct ForgetfulRecorder {
    records: Cell<u64>,
    lost: Cell<u64>,
}

impl EventRecorder for ForgetfulRecorder {
    fn record(&self, _result: &ExecutionResult, _warmup: bool) {
        self.records.set(self.records.get() + 1);
        self.lost.set(self.lost.get() + self.records.get() % 2);
    }
    fn flush(&self) {}
    fn take_lost(&self) -> u64 {
        self.lost.take()
    }
}

#[test]
fn the_result_says_what_is_missing_in_the_event_log() {
    let sim = Sim::start();
    // The log covers the warmup, too.
    let config = TestConfig {
        warmup: Some(secs(1)),
        duration: secs(2),
        ..one_second_at(100.0)
    };
    let result = http_test(config, |_| MockExecutor::instant())
        .event_recorder_factory(Box::new(|_| Box::<ForgetfulRecorder>::default()))
        .run()
        .unwrap();
    assert_eq!((result.total_requests, result.event_log_drops), (100, 100));
    assert_eq!(sim.elapsed(), START_LEAD + secs(2) + WORKER_EXIT);
}

#[test]
fn released_controller_continues_from_the_held_rate() {
    let sim = Sim::start();
    let rate: RateConfig = serde_json::from_value(serde_json::json!({ "type": "Adaptive",
        "bounds": { "min_rps": 10.0, "max_rps": 2000.0 },
        "initial_rps": 100.0,
        "constraints": [
            { "type": "Threshold", "id": "errors", "metric": "ErrorRate", "threshold": 50.0 },
        ],
    }))
    .unwrap();
    let config = TestConfig {
        targets: vec!["http://mock.test/".into()],
        duration: secs(8),
        rate,
        cores: 1,
        control_interval: secs(1),
        ..Default::default()
    };

    let (tx, rx) = flume::unbounded();
    let targets = Rc::new(RefCell::new(Vec::new()));
    let seen = targets.clone();
    // Commands are sent from the progress callback: hold after the 2nd tick,
    // release after the 4th.
    let result = http_test(config, |_| MockExecutor::instant())
        .external_commands(rx)
        .on_progress(move |update| {
            let mut seen = seen.borrow_mut();
            seen.push(update.target_rps);
            match seen.len() {
                2 => tx
                    .send(WorkerCommand::Hold(HoldCommand::Hold(1000.0)))
                    .unwrap(),
                4 => tx.send(WorkerCommand::Hold(HoldCommand::Release)).unwrap(),
                _ => {}
            }
        })
        .run()
        .unwrap();

    // Nothing objects, so the rate grows by 10 % in 3 s: by the third root of
    // that at every tick.
    let grown = |rate: f64, ticks: u32| (0..ticks).fold(rate, |r, _| r * 1.1f64.powf(1.0 / 3.0));
    let expected = [
        grown(100.0, 1),
        grown(100.0, 2),
        1000.0,
        1000.0,
        grown(1000.0, 1),
        grown(1000.0, 2),
        grown(1000.0, 3),
        grown(1000.0, 4),
    ];
    assert_eq!(*targets.borrow(), expected);
    // A rate applies for the second after its tick: the first one from the
    // start, the held one in place of the second one, and the last one never.
    // One request is due at the start, and one whenever the rates have added up
    // to another one.
    let due = 100.0 + expected[0] + 3.0 * 1000.0 + expected[4..7].iter().sum::<f64>();
    assert_eq!(result.total_requests, 1 + due as u64);
    assert_eq!(sim.elapsed(), START_LEAD + secs(8) + WORKER_EXIT);
    // For two ticks.
    let note = "somebody held the rate at 1000 requests/s for ";
    assert_held(&result, note, 1.5);
}

#[test]
fn invalid_rate_config_is_an_error_before_anything_runs() {
    let sim = Sim::start();
    let config = TestConfig {
        targets: vec!["http://mock.test/".into()],
        duration: secs(60),
        rate: RateConfig::Step { steps: vec![] },
        cores: 1,
        ..Default::default()
    };
    let error = run_test(config, |_| MockExecutor::instant()).unwrap_err();
    assert!(error.to_string().contains("steps"), "{error}");
    assert_eq!((sim.actors(), sim.elapsed()), (0, Duration::ZERO));
}

// ---------------------------------------------------------------------------
// Servers that stop answering
// ---------------------------------------------------------------------------

/// Answers at once, but no request that starts later than `healthy_for` after
/// the first one.
struct StallingExecutor {
    healthy_for: Duration,
    first: std::cell::OnceCell<Instant>,
}

impl RequestExecutor for StallingExecutor {
    type Spec = HttpRequestSpec;
    type PacketSource = netanvil_types::NoopPacketSource;

    async fn execute(&self, spec: &HttpRequestSpec, context: &RequestContext) -> ExecutionResult {
        let first = *self.first.get_or_init(netanvil_clock::now);
        if netanvil_clock::since(first) > self.healthy_for {
            std::future::pending::<()>().await;
        }
        MockExecutor::instant().execute(spec, context).await
    }
}

#[test]
fn a_server_that_stalls_halfway_is_noticed_during_and_after_the_test() {
    let sim = Sim::start();
    let config = TestConfig {
        duration: secs(4),
        control_interval: secs(1),
        drain_timeout: Some(ms(100)),
        ..one_second_at(200.0)
    };
    let seen = Rc::new(RefCell::new(Vec::new()));
    let ticks = seen.clone();
    let result = http_test(config, |_| StallingExecutor {
        healthy_for: ms(1500),
        first: Default::default(),
    })
    .on_progress(move |p| ticks.borrow_mut().push(p.saturation.server_signals.clone()))
    .run()
    .unwrap();

    assert_eq!(result.total_errors, 0, "{:?}", result.counts);
    // Each worker has 151 requests in the 1.5 s after its first one.
    assert_eq!(result.total_requests, 2 * 151);
    assert_eq!(result.abandoned_requests, 800 - 2 * 151);
    assert_eq!(result.saturation.server_signals, [ServerSignal::Unfinished]);
    assert_eq!(
        result.saturation.assessment,
        SaturationAssessment::ServerSaturated
    );
    let none = vec![];
    let stalled = vec![ServerSignal::NoResponses];
    let ticks = seen.borrow();
    assert_eq!(*ticks, [none.clone(), none, stalled.clone(), stalled]);
    assert_eq!(sim.elapsed(), START_LEAD + secs(4) + ms(100) + WORKER_EXIT);
}

/// Its call number 100 takes very long, as in a plugin with an endless loop.
struct SlowGenerator(u32);

impl RequestGenerator for SlowGenerator {
    type Spec = HttpRequestSpec;

    fn generate(&mut self, _context: &RequestContext) -> Result<HttpRequestSpec, GenerateError> {
        self.0 += 1;
        if self.0 == 100 {
            // The thread of the worker computes for so long.
            netanvil_clock::blocking::sleep(secs(6));
        }
        Ok(HttpRequestSpec {
            method: http::Method::GET,
            url: "http://localhost/".into(),
            ..Default::default()
        })
    }
}

#[test]
fn a_generator_that_hangs_does_not_blame_the_server() {
    let sim = Sim::start();
    let mut config = TestConfig {
        duration: secs(9),
        control_interval: secs(1),
        ..one_second_at(200.0)
    };
    // They seem to be in flight for as long as the generator hangs.
    config.max_in_flight = 2.into();
    let seen = Rc::new(RefCell::new(Vec::new()));
    let ticks = seen.clone();
    let latency = ms(5);
    let result = http_test(config, move |_| MockExecutor::with_latency(latency))
        .generator_factory(Box::new(|_| Box::new(SlowGenerator(0))))
        .on_progress(move |p| ticks.borrow_mut().push(p.saturation.clone()))
        .run()
        .unwrap();
    // The workers hang from just before the first tick, where their last
    // reports are 50 ms old, until just before the seventh. A worker counts as
    // hanging once nothing has come from it for 1.5 s.
    let hangs = (vec![ClientSignal::UnresponsiveWorker], vec![]);
    let fine: (Vec<ClientSignal>, Vec<ServerSignal>) = (vec![], vec![]);
    let expected = [
        &fine, &fine, &hangs, &hangs, &hangs, &hangs, &fine, &fine, &fine,
    ];
    let signals = |t: &SaturationInfo| (t.client_signals.clone(), t.server_signals.clone());
    let ticks: Vec<_> = seen.borrow().iter().map(signals).collect();
    assert_eq!(ticks.iter().collect::<Vec<_>>(), expected);
    let end = result.saturation;
    assert_eq!(signals(&end), hangs);
    // Each worker sends 99 requests and the one that hangs. Of the 600 that are
    // overdue then it has room for one, and it sends the 200 after them.
    assert_eq!(result.total_requests, 2 * (99 + 1 + 1 + 200));
    assert_eq!(end.in_flight_drops, 2 * 599);
    assert_eq!(end.backpressure_drops, 0);
    assert_eq!(sim.elapsed(), START_LEAD + secs(9) + WORKER_EXIT);
}

#[test]
fn request_ids_are_unique_across_the_workers_of_a_test() {
    let sim = Sim::start();
    // No worker has a CPU of its own here, as on a machine with fewer CPUs than
    // workers.
    let cores = 6;
    let config = TestConfig {
        targets: vec!["http://mock.test/".into()],
        duration: secs(1),
        rate: RateConfig::Static {
            rps: 20.0 * cores as f64,
        },
        cores,
        ..Default::default()
    };
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = seen.clone();

    run_test(config, move |_| RecordingExecutor(record.clone())).unwrap();

    // Every worker sends its 20 requests, and counts them in steps of the
    // number of workers, from its own number.
    let mut seen = std::mem::take(&mut *seen.lock().unwrap());
    seen.sort_unstable();
    let ids = |core: usize| (0..20).map(move |n| (core, (n * cores + core) as u64));
    let expected: Vec<_> = (0..cores).flat_map(ids).collect();
    assert_eq!(seen, expected);
    assert_eq!(sim.elapsed(), START_LEAD + secs(1) + WORKER_EXIT);
}

// ---------------------------------------------------------------------------
// What the engine does with the machine
//
// These tests are about the kernel, the CPUs or real threads and sockets: CPU
// time, affinity, priorities, open files, connections, a thread that has more
// to do than its CPU can. None of that exists on a simulated clock, where work
// takes no time and the engine leaves the thread of its test as it is. So they
// run on real threads and the real clock, and take the time they take.
// ---------------------------------------------------------------------------

/// CPU time that the calling thread has used.
fn cpu_time() -> Duration {
    let mut time = std::mem::MaybeUninit::<libc::timespec>::uninit();
    // SAFETY: the pointer is valid, and a successful call has written to it.
    let time = unsafe {
        let clock = libc::CLOCK_THREAD_CPUTIME_ID;
        assert_eq!(libc::clock_gettime(clock, time.as_mut_ptr()), 0);
        time.assume_init()
    };
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

/// Real threads, which nobody joins after the panic.
#[test]
fn threads_end_if_the_calling_thread_panics() {
    let alive = Arc::new(());
    let in_factory = alive.clone();
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        http_test(an_hour_at(100.0), move |_| {
            let _ = &in_factory;
            MockExecutor::instant()
        })
        .on_progress(|_| panic!("deliberate panic"))
        .run()
    }));
    assert!(outcome.is_err());
    // The factory is dropped together with the last worker thread.
    let deadline = std::time::Instant::now() + secs(10);
    while Arc::strong_count(&alive) > 1 {
        let now = std::time::Instant::now();
        assert!(now < deadline, "worker threads are still running");
        std::thread::sleep(ms(5));
    }
}

/// It must not take the changes of the rate for overdue because the setup took
/// time.
#[test]
fn the_coordinator_sleeps_between_steps_after_a_slow_setup() {
    let config = TestConfig {
        duration: ms(1500),
        rate: RateConfig::Step {
            steps: (0..5).map(|i| (ms(300) * i, 10.0)).collect(),
        },
        ..one_second_at(1.0)
    };
    let before = cpu_time();
    run_test(config, move |_| {
        std::thread::sleep(ms(1000));
        MockExecutor::instant()
    })
    .unwrap();
    let used = cpu_time() - before;
    assert!(used < ms(300), "{used:?} of CPU time");
}

#[test]
fn the_calling_thread_keeps_its_cpu_affinity() {
    let before = affinity(Thread::Current).unwrap();
    let config = TestConfig {
        cores: 1,
        ..one_second_at(10.0)
    };
    run_test(config, |_| MockExecutor::instant()).unwrap();
    assert_eq!(affinity(Thread::Current).unwrap(), before);
}

#[test]
fn all_threads_stay_on_the_allowed_cpus() {
    // Affinity is per thread; do not disturb the test runner's.
    std::thread::spawn(|| {
        let cpu = affinity(Thread::Current).unwrap().iter().last().unwrap();
        let only = CpuSet::from_iter([cpu]);
        set_affinity(Thread::Current, &only).unwrap();
        run_test(one_second_at(10.0), move |_| {
            assert_eq!(affinity(Thread::Current).unwrap(), only);
            MockExecutor::instant()
        })
        .unwrap();
    })
    .join()
    .unwrap();
}

/// A number from a file under `/proc/self`.
#[cfg(target_os = "linux")]
fn proc_self(file: &str, name: &str) -> usize {
    let text = std::fs::read_to_string(format!("/proc/self/{file}")).unwrap();
    let line = text.lines().find_map(|line| line.strip_prefix(name));
    let first = line.unwrap().split_whitespace().next().unwrap();
    first.parse().unwrap_or(usize::MAX)
}

/// If the table of open files has to grow, whoever opens the next one waits for
/// milliseconds.
#[test]
#[cfg(target_os = "linux")]
fn there_is_room_for_all_sockets_before_the_test_starts() {
    let mut config = one_second_at(10.0);
    config.cores = 2;
    // More than all other tests in this process have.
    config.max_in_flight = 3_000.into();
    let allowed = proc_self("limits", "Max open files");
    run_test(config, move |_| {
        let room = proc_self("status", "FDSize:");
        assert!(room >= allowed.min(2 * 3_000), "room for {room} files");
        MockExecutor::instant()
    })
    .unwrap();
}

/// The nice value of the current thread.
#[cfg(target_os = "linux")]
fn nice() -> i32 {
    let stat = std::fs::read_to_string("/proc/thread-self/stat").unwrap();
    // The name before the parenthesis can contain anything.
    let (_, fields) = stat.rsplit_once(") ").unwrap();
    fields.split(' ').nth(16).unwrap().parse().unwrap()
}

/// Workers can be busy all the time, and the coordinator has to stop them then.
#[test]
#[cfg(target_os = "linux")]
fn the_coordinator_has_more_priority_than_the_workers() {
    let before = nice();
    let of_workers = Arc::new(Mutex::new(HashSet::new()));
    let of_coordinator = Arc::new(Mutex::new(HashSet::new()));
    let (workers, coordinator) = (of_workers.clone(), of_coordinator.clone());
    http_test(one_second_at(100.0), move |_| {
        workers.lock().unwrap().insert(nice());
        MockExecutor::instant()
    })
    .on_progress(move |_| {
        coordinator.lock().unwrap().insert(nice());
    })
    .run()
    .unwrap();
    // The caller gets its thread back as it was.
    assert_eq!(nice(), before);
    let only = |set: &Mutex<HashSet<i32>>| {
        let set = set.lock().unwrap();
        assert_eq!(set.len(), 1, "{set:?}");
        *set.iter().next().unwrap()
    };
    let (worker, coordinator) = (only(&of_workers), only(&of_coordinator));
    if worker == before {
        eprintln!("no right to raise the priority");
        assert_eq!(coordinator, before);
    } else {
        assert!(coordinator < worker, "{coordinator}, {worker}");
    }
}

#[test]
fn tests_that_run_at_the_same_time_use_different_cpus() {
    let all_have_started = Arc::new(std::sync::Barrier::new(3));
    let tests: Vec<_> = (0..3)
        .map(|_| {
            let all_have_started = all_have_started.clone();
            std::thread::spawn(|| {
                let (tx, rx) = flume::unbounded();
                run_test(one_second_at(10.0), move |_| {
                    all_have_started.wait();
                    tx.send(affinity(Thread::Current).unwrap()).unwrap();
                    MockExecutor::instant()
                })
                .unwrap();
                rx.recv().unwrap()
            })
        })
        .collect();
    if affinity(Thread::Current).unwrap().len() == 1 {
        return;
    }
    let mut pinned = HashSet::new();
    for test in tests {
        // Those without a CPU of their own may use all.
        let cpus = test.join().unwrap();
        if cpus.len() == 1 {
            assert!(pinned.insert(cpus.to_string()), "two tests on CPU {cpus}");
        }
    }
}

/// Accepts connections and keeps them open. Answers all requests or none.
/// Reports the opening (+1) and the end (-1) of each connection.
fn http_server(answers: bool) -> (std::net::SocketAddr, flume::Receiver<i32>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = flume::unbounded();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let tx = tx.clone();
            std::thread::spawn(move || {
                tx.send(1).unwrap();
                let mut buffer = [0; 4096];
                while stream.read(&mut buffer).is_ok_and(|n| n > 0) {
                    if answers {
                        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n");
                    }
                }
                let _ = tx.send(-1);
            });
        }
    });
    (addr, rx)
}

/// Run a test against such a server and check its connections afterwards.
/// Returns the number of requests that were abandoned.
fn abandoned_after_closing_all_connections(answers: bool) -> u64 {
    let (addr, connections) = http_server(answers);
    let config = TestConfig {
        targets: vec![format!("http://{addr}/")],
        drain_timeout: Some(ms(500)),
        ..one_second_at(50.0)
    };
    let result = run_test(config, |_| {
        netanvil_http::HttpExecutor::with_timeout(secs(60))
    })
    .unwrap();

    let mut open = 0;
    let mut total = 0;
    while let Ok(change) = connections.recv_timeout(secs(2)) {
        open += change;
        total += change.max(0);
    }
    assert!(total > 0);
    assert_eq!(open, 0, "of {total} connections");
    result.abandoned_requests
}

#[test]
fn connections_of_abandoned_requests_are_closed() {
    assert_eq!(abandoned_after_closing_all_connections(false), 50);
}

#[test]
fn idle_connections_are_closed() {
    assert_eq!(abandoned_after_closing_all_connections(true), 0);
}

/// The timer cannot keep up with this rate. The result must not claim more than
/// the limit on requests in flight makes possible.
///
/// That needs a timer that is behind while the workers go on, because it has
/// more to do than a CPU can. On a simulated clock a timer is only as far
/// behind as the test says that its work costs: see
/// `a_timer_that_cannot_keep_up_hands_out_what_it_has_time_for`.
#[test]
fn an_overloaded_timer_does_not_make_the_rate_look_higher() {
    let config = TestConfig {
        max_requests: Some(300),
        cores: 1,
        max_in_flight: 5.into(),
        ..an_hour_at(5_000_000.0)
    };
    let latency = ms(20);
    let result = run_test(config, move |_| MockExecutor::with_latency(latency)).unwrap();
    assert_eq!(result.total_requests, 300);
    // 5 every 20 ms, and the last ones are only sent, not answered.
    let least = latency * (300 / 5 - 1);
    assert!(result.duration >= least, "{:?}", result.duration);
}

/// CPU time a thread of this process has used, and whether it has real-time
/// priority.
fn timer_thread_usage() -> Option<(Duration, bool)> {
    std::fs::read_dir("/proc/self/task").ok()?.find_map(|task| {
        let task = task.ok()?.path();
        let read = |file| std::fs::read_to_string(task.join(file)).ok();
        if read("comm")?.trim() != "netanvil-timer" {
            return None;
        }
        // The first field is the time on the CPU in nanoseconds.
        let used = read("schedstat")?.split(' ').next()?.parse().ok()?;
        let id = task.file_name()?.to_str()?.parse().ok()?;
        // SAFETY: only reads the policy of a thread.
        let policy = unsafe { libc::sched_getscheduler(id) };
        Some((Duration::from_nanos(used), policy == libc::SCHED_FIFO))
    })
}

/// Otherwise the kernel stops it for 50 ms in every second, if it has more to do
/// than it can, as here. Runs without other
/// tests in this process, which have timer threads of the same name.
#[test]
#[ignore = "needs CAP_SYS_NICE and a process of its own"]
fn a_real_time_timer_thread_takes_breaks() {
    let config = TestConfig {
        targets: vec!["http://localhost/".into()],
        duration: secs(3),
        rate: RateConfig::Static { rps: 5_000_000.0 },
        cores: 1,
        ..Default::default()
    };
    let test = std::thread::spawn(|| run_test(config, |_| MockExecutor::instant()));
    std::thread::sleep(secs(1));
    let start = Instant::now();
    let (before, is_real_time) = timer_thread_usage().expect("the timer runs");
    assert!(is_real_time, "no right to use real-time priority");
    std::thread::sleep(ms(1500));
    let elapsed = start.elapsed();
    let (after, _) = timer_thread_usage().expect("the timer still runs");
    test.join().unwrap().unwrap();
    let awake = (after - before).as_secs_f64() / elapsed.as_secs_f64();
    assert!(awake < 0.93, "awake {awake:.3} of the time");
}
