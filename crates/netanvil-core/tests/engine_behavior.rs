mod common;

use std::cell::Cell;
use std::collections::HashSet;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{http_test, run_test};
use netanvil_core::{TestResult, WorkerCommand, WorkersObserver, WorkersUpdate};
use netanvil_topology::{affinity, set_affinity, CpuSet, Thread};
use netanvil_types::{
    EventRecorder, ExecutionResult, GenerateError, HoldCommand, HttpRequestSpec, NetAnvilError,
    RateConfig, RequestContext, RequestExecutor, RequestGenerator, TestConfig, TimingBreakdown,
};

// ---------------------------------------------------------------------------
// Mock executor: instant success with configurable latency
// ---------------------------------------------------------------------------

struct MockExecutor {
    latency: Duration,
}

impl MockExecutor {
    fn instant() -> Self {
        Self {
            latency: Duration::from_micros(50),
        }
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
            compio::time::sleep(self.latency).await;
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
    let config = TestConfig {
        targets: vec!["http://mock.test/".into()],
        duration: Duration::from_secs(2),
        rate: RateConfig::Static { rps: 200.0 },
        cores: 2,
        control_interval: Duration::from_secs(1),
        ..Default::default()
    };

    let result = run_test(config, |_| MockExecutor::instant()).unwrap();

    let expected = 400u64; // 200 RPS * 2s
    let lower = (expected as f64 * 0.70) as u64;
    let upper = (expected as f64 * 1.30) as u64;

    assert!(
        result.total_requests >= lower && result.total_requests <= upper,
        "expected ~{expected} requests, got {} (bounds: {lower}..{upper})",
        result.total_requests
    );
    assert_eq!(result.total_errors, 0, "{:?}", result.counts);
    assert!(
        result.request_rate > 100.0,
        "rate too low: {}",
        result.request_rate
    );
}

#[test]
fn engine_records_latency_percentiles() {
    let config = TestConfig {
        targets: vec!["http://mock.test/".into()],
        duration: Duration::from_secs(2),
        rate: RateConfig::Static { rps: 100.0 },
        cores: 1,
        control_interval: Duration::from_secs(1),
        ..Default::default()
    };

    let result = run_test(config, |_| {
        MockExecutor::with_latency(Duration::from_millis(5))
    })
    .unwrap();

    assert_eq!(result.total_requests, 200);
    // The executor always reports 5ms (the histogram rounds to 3 digits). The
    // latency includes delays in the client, which depend on the machine.
    let expected = Duration::from_millis(5);
    let service_time = result.service_time_p50.unwrap();
    assert!(service_time.abs_diff(expected) < Duration::from_micros(50));
    assert!(result.latency_p50 >= Some(expected.mul_f64(0.99)));
}

#[test]
fn engine_tracks_errors() {
    let config = TestConfig {
        targets: vec!["http://mock.test/".into()],
        duration: Duration::from_secs(3),
        rate: RateConfig::Static { rps: 100.0 },
        cores: 1,
        control_interval: Duration::from_secs(1),
        ..Default::default()
    };

    let result = run_test(config, |_| ErrorExecutor).unwrap();

    assert!(result.total_requests > 50);
    assert_eq!(
        result.total_requests, result.total_errors,
        "{:?}",
        result.counts
    );
    assert_eq!(result.error_rate, Some(1.0));
    // Nothing that failed has a latency.
    assert_eq!((result.latency_p99, result.service_time_max), (None, None));
}

#[test]
fn engine_scales_across_cores() {
    // Run at 200 RPS with 1 core, then 4 cores. Both should hit the target.
    for cores in [1, 4] {
        let config = TestConfig {
            targets: vec!["http://mock.test/".into()],
            duration: Duration::from_secs(2),
            rate: RateConfig::Static { rps: 200.0 },
            cores,
            control_interval: Duration::from_secs(1),
            ..Default::default()
        };

        let result = run_test(config, |_| MockExecutor::instant()).unwrap();

        let expected = 400u64;
        let lower = (expected as f64 * 0.65) as u64;
        let upper = (expected as f64 * 1.35) as u64;

        assert!(
            result.total_requests >= lower && result.total_requests <= upper,
            "cores={cores}: expected ~{expected} requests, got {} (bounds: {lower}..{upper})",
            result.total_requests
        );
    }
}

#[test]
fn engine_step_rate_changes_throughput() {
    let config = TestConfig {
        targets: vec!["http://mock.test/".into()],
        duration: Duration::from_secs(4),
        rate: RateConfig::Step {
            steps: vec![
                (Duration::from_secs(0), 100.0),
                (Duration::from_secs(2), 400.0),
            ],
        },
        cores: 2,
        control_interval: Duration::from_secs(1),
        ..Default::default()
    };

    let result = run_test(config, |_| MockExecutor::instant()).unwrap();

    // 2s at 100 RPS + 2s at 400 RPS = 200 + 800 = 1000
    let expected = 1000u64;
    let lower = (expected as f64 * 0.60) as u64;
    let upper = (expected as f64 * 1.40) as u64;

    assert!(
        result.total_requests >= lower && result.total_requests <= upper,
        "expected ~{expected} requests with step rate, got {} (bounds: {lower}..{upper})",
        result.total_requests
    );
}

/// Not only when the next window ends, which here is the end of the test.
#[test]
fn steps_take_effect_at_their_time() {
    let secs = Duration::from_secs;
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
    // second 1050. A change that is a tenth of a second late, as on a busy
    // machine, makes a difference of 45.
    let requests = result.total_requests;
    assert!((400..=800).contains(&requests), "{requests}");
    // That is also what is considered to have been due.
    let achieved = result.saturation.rate_achievement;
    assert!((0.7..1.4).contains(&achieved), "{achieved}");
}

#[test]
fn commands_do_not_wait_for_the_end_of_a_window() {
    let config = TestConfig {
        duration: Duration::from_secs(60),
        control_interval: Duration::from_secs(60),
        ..one_second_at(0.0)
    };
    let (tx, rx) = flume::unbounded();
    let (ready_tx, ready_rx) = flume::bounded(1);
    let sender = std::thread::spawn(move || {
        ready_rx.recv().unwrap();
        for (rps, millis) in [(100.0, 1000), (0.0, 1000)] {
            tx.send(WorkerCommand::Hold(netanvil_types::HoldCommand::Hold(rps)))
                .unwrap();
            std::thread::sleep(Duration::from_millis(millis));
        }
        let (response_tx, response_rx) = flume::bounded(1);
        tx.send(WorkerCommand::ControllerInfo { response_tx })
            .unwrap();
        let answer = response_rx.recv_timeout(Duration::from_secs(20));
        tx.send(WorkerCommand::Stop).unwrap();
        answer.expect("nobody has answered");
    });
    let start = std::time::Instant::now();
    let result = http_test(config, |_| MockExecutor::instant())
        .external_commands(rx)
        .ready_signal(ready_tx)
        .run()
        .unwrap();
    sender.join().unwrap();
    let requests = result.total_requests;
    assert!((80..=110).contains(&requests), "{requests}");
    assert!(start.elapsed() < Duration::from_secs(20));
}

// ---------------------------------------------------------------------------
// Shutdown accounting
// ---------------------------------------------------------------------------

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

#[test]
fn requests_in_flight_at_the_end_are_part_of_the_result() {
    // Half of the requests are still running when the last one is sent.
    let result = run_test(one_second_at(100.0), |_| {
        MockExecutor::with_latency(Duration::from_millis(500))
    })
    .unwrap();
    assert_eq!(result.total_requests, 100);
    assert_eq!(result.abandoned_requests, 0);
    // The wait for the last responses does not dilute the rate. The last request
    // itself may be a bit late.
    assert_near(result.duration.as_secs_f64(), 1.0, 0.2);
}

#[test]
fn unfinished_requests_are_reported_as_abandoned() {
    let config = TestConfig {
        drain_timeout: Some(Duration::from_millis(100)),
        ..one_second_at(100.0)
    };
    let result = run_test(config, |_| {
        MockExecutor::with_latency(Duration::from_secs(3600))
    })
    .unwrap();
    assert_eq!(result.total_requests, 0);
    assert_eq!(result.abandoned_requests, 100);
}

/// When requests were started and when they were due, for each core.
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
        let start = (context.core_id, Instant::now(), context.intended_time);
        self.starts.lock().unwrap().push(start);
        self.inner.execute(spec, context).await
    }
}

/// How many requests were left out before a stop after `duration`, at 100 per
/// second on two cores. Each core starts them in the order in which they are due.
fn missing_before_the_stop(starts: &Starts, duration: Duration) -> usize {
    let first = starts.iter().map(|(_, _, due)| *due).min().unwrap();
    let before = starts.iter().filter(|(_, at, _)| *at < first + duration);
    let before: Vec<_> = before.collect();
    let missing = (0..2).map(|core| {
        let of_core = before.iter().filter(|(id, _, _)| *id == core);
        let due: Vec<Instant> = of_core.map(|(_, _, due)| *due).collect();
        let gaps = due.windows(2).map(|pair| (pair[1] - pair[0]).as_secs_f64());
        gaps.map(|gap| (gap / 0.02).round() as usize - 1)
            .sum::<usize>()
    });
    missing.sum()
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
        let config = TestConfig {
            drain_timeout: Some(Duration::from_secs(3600)),
            ..an_hour_at(100.0)
        };
        let (tx, rx) = flume::unbounded();
        let (ready_tx, ready_rx) = flume::bounded(1);
        let sender = std::thread::spawn(move || {
            ready_rx.recv().unwrap();
            for command in commands {
                std::thread::sleep(Duration::from_millis(500));
                tx.send(command).unwrap();
            }
        });
        let starts = Arc::new(Mutex::new(Vec::new()));
        let recorded = starts.clone();
        let start = Instant::now();
        let result = http_test(config, move |_| StartRecorder {
            inner: MockExecutor::with_latency(Duration::from_secs(latency)),
            starts: recorded.clone(),
        })
        .external_commands(rx)
        .ready_signal(ready_tx)
        .run()
        .unwrap();
        sender.join().unwrap();
        assert!(start.elapsed() < Duration::from_secs(20));
        assert!(result.incomplete.is_some());
        let (finished, abandoned) = (result.total_requests, result.abandoned_requests);
        let starts = std::mem::take(&mut *starts.lock().unwrap());
        assert!(!starts.is_empty());
        assert_eq!(result.saturation.backpressure_drops, 0);
        assert_eq!(missing_before_the_stop(&starts, result.duration), 0);
        // Those that a worker would have started late after the stop are abandoned
        // in any case. That happens on a busy machine.
        assert_eq!(finished, if waits { starts.len() as u64 } else { 0 });
        let due = (result.duration.as_secs_f64() * 100.0) as u64;
        assert!(finished + abandoned >= due, "{due} due, {result:?}");
    }
}

#[test]
fn drops_at_the_in_flight_limit_are_part_of_the_result() {
    let mut config = one_second_at(100.0);
    config.max_in_flight = 5.into();
    let result = run_test(config, |_| {
        MockExecutor::with_latency(Duration::from_millis(1500))
    })
    .unwrap();
    // Nothing completes while requests are being sent.
    assert_eq!(result.total_requests, 10);
    assert_eq!(result.saturation.in_flight_drops, 90);
    let achieved = result.saturation.rate_achievement;
    assert!((achieved - 0.1).abs() < 0.001, "{achieved}");
    assert_eq!(result.saturation.in_flight_capacity, 10);
}

/// Whoever connects commands only to look at a test, or to stop it, must not
/// change how it runs.
#[test]
fn commands_only_raise_the_in_flight_limit_if_they_may_raise_the_rate() {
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
    let seen = Arc::new(Mutex::new(Vec::new()));
    let config = TestConfig {
        duration: Duration::from_secs(2),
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
    assert!(sums.iter().all(|sum| *sum <= total / 2), "{seen:?} {total}");
    assert!(sums.iter().all(|sum| *sum > 0), "{seen:?}");
}

// ---------------------------------------------------------------------------
// Start and failure handling
// ---------------------------------------------------------------------------

#[test]
fn worker_setup_time_is_not_measured_as_latency() {
    let result = run_test(one_second_at(100.0), |_| {
        std::thread::sleep(Duration::from_secs(2));
        MockExecutor::instant()
    })
    .unwrap();
    assert_eq!(result.total_requests, 100);
    assert!(
        result.latency_max.unwrap() < Duration::from_secs(1),
        "{:?}",
        result.latency_max
    );
}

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

/// It must not take the changes of the rate for overdue because the setup took
/// time.
#[test]
fn the_coordinator_sleeps_between_steps_after_a_slow_setup() {
    let millis = Duration::from_millis;
    let config = TestConfig {
        duration: millis(1500),
        rate: RateConfig::Step {
            steps: (0..5).map(|i| (millis(300) * i, 10.0)).collect(),
        },
        ..one_second_at(1.0)
    };
    let before = cpu_time();
    run_test(config, move |_| {
        std::thread::sleep(millis(1000));
        MockExecutor::instant()
    })
    .unwrap();
    let used = cpu_time() - before;
    assert!(used < millis(300), "{used:?} of CPU time");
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
        duration: Duration::from_secs(3600),
        ..one_second_at(rps)
    }
}

#[test]
fn a_panicking_worker_fails_the_test_promptly() {
    let start = Instant::now();
    // Requests of the healthy worker never finish, and must not be waited for.
    let error = http_test(an_hour_at(100.0), |_| {
        MockExecutor::with_latency(Duration::from_secs(3600))
    })
    .generator_factory(Box::new(|core_id| {
        let requests = if core_id == 0 { 3 } else { u32::MAX };
        Box::new(PanickingGenerator(requests))
    }))
    .run()
    .unwrap_err();
    assert!(matches!(error, NetAnvilError::Engine(_)), "{error}");
    assert!(error.to_string().contains("deliberate panic"), "{error}");
    assert!(start.elapsed() < Duration::from_secs(10));
}

#[test]
fn a_panicking_factory_fails_the_test() {
    let error = http_test(an_hour_at(100.0), |_| MockExecutor::instant())
        .generator_factory(Box::new(|core_id| {
            assert_ne!(core_id, 1, "deliberate panic");
            Box::new(PanickingGenerator(u32::MAX))
        }))
        .run()
        .unwrap_err();
    assert!(matches!(error, NetAnvilError::Engine(_)), "{error}");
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
    for rps in [f64::NAN, f64::INFINITY, -1.0] {
        let error = run_test(an_hour_at(rps), |_| -> MockExecutor {
            unreachable!("no worker may start")
        })
        .unwrap_err();
        assert!(matches!(error, NetAnvilError::Config(_)), "{error}");
    }
}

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
    let deadline = Instant::now() + Duration::from_secs(10);
    while Arc::strong_count(&alive) > 1 {
        assert!(
            Instant::now() < deadline,
            "worker threads are still running"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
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

// ---------------------------------------------------------------------------
// Setup
// ---------------------------------------------------------------------------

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

#[test]
fn a_stop_during_setup_is_honoured_at_once() {
    let (tx, rx) = flume::unbounded();
    tx.send(WorkerCommand::Stop).unwrap();
    let start = Instant::now();
    let error = http_test(an_hour_at(100.0), |_| {
        std::thread::sleep(Duration::from_secs(10));
        MockExecutor::instant()
    })
    .external_commands(rx)
    .run()
    .unwrap_err();
    assert!(error.to_string().contains("stopped"), "{error}");
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[test]
fn a_test_nobody_waits_for_is_not_started() {
    let (ready_tx, ready_rx) = flume::bounded(1);
    drop(ready_rx);
    let (result_tx, result_rx) = flume::bounded(1);
    std::thread::spawn(move || {
        let result = http_test(an_hour_at(100.0), |_| MockExecutor::instant())
            .ready_signal(ready_tx)
            .run();
        let _ = result_tx.send(result);
    });
    let error = result_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("the test was started")
        .unwrap_err();
    assert!(matches!(error, NetAnvilError::Engine(_)), "{error}");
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
    let steps = vec![(Duration::ZERO, 2.0), (Duration::from_secs(3000), 500.0)];
    // Each command makes a slow rate fast, or a fast one slow.
    let tests = [
        (
            RateConfig::Static { rps: 2.0 },
            false,
            vec![
                ("a hold", hold(500.0), json!({})),
                ("the end of a hold", release(), json!({})),
                ("set_rate", None, json!({ "rps": 500.0 })),
                ("a pause", hold(0.0), json!({})),
                ("the end of a pause", release(), json!({})),
                ("set_rate", None, json!({ "rps": 2.0 })),
            ],
        ),
        (
            RateConfig::Step { steps },
            false,
            vec![
                ("jump_to_step", None, json!({ "step_index": 1 })),
                ("jump_to_step", None, json!({ "step_index": 0 })),
                ("set_step_rps", None, json!({ "rps": 500.0 })),
                ("a pause", hold(0.0), json!({})),
                ("the end of a pause", release(), json!({})),
            ],
        ),
        (
            adaptive(2.0),
            false,
            vec![
                ("set_min_rps", None, json!({ "min_rps": 500.0 })),
                ("a pause", hold(0.0), json!({})),
                // It goes on from the held rate, but within its bounds.
                ("the end of a pause", release(), json!({})),
            ],
        ),
        (
            adaptive(500.0),
            true,
            vec![("set_max_rps", None, json!({ "max_rps": 2.0 }))],
        ),
    ];
    for (rate, mut is_fast, commands) in tests {
        let config = TestConfig {
            rate,
            control_interval: Duration::from_secs(60),
            ..an_hour_at(2.0)
        };
        let sent = Arc::new(AtomicU64::new(0));
        let count = sent.clone();
        let (tx, rx) = flume::unbounded();
        let (ready_tx, ready_rx) = flume::bounded(1);
        let user = std::thread::spawn(move || {
            ready_rx.recv().unwrap();
            let mut too_late = None;
            'commands: for (name, command, params) in commands {
                let given = Instant::now();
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
                        response_rx.recv().unwrap().unwrap();
                    }
                }
                is_fast = !is_fast;
                loop {
                    let before = sent.load(Ordering::Relaxed);
                    std::thread::sleep(Duration::from_millis(300));
                    let new = sent.load(Ordering::Relaxed) - before;
                    if (new > 50) == is_fast {
                        break;
                    }
                    if given.elapsed() > Duration::from_secs(20) {
                        too_late = Some(name);
                        break 'commands;
                    }
                }
            }
            // Also after a failure, or the test would last for an hour.
            tx.send(WorkerCommand::Stop).unwrap();
            too_late
        });
        http_test(config, move |_| Counted(count.clone()))
            .external_commands(rx)
            .ready_signal(ready_tx)
            .run()
            .unwrap();
        assert_eq!(user.join().unwrap(), None);
    }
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
fn commands_sent_during_setup_take_effect() {
    let (tx, rx) = flume::unbounded();
    tx.send(WorkerCommand::Hold(HoldCommand::Hold(0.0)))
        .unwrap();
    let result = http_test(one_second_at(100.0), |_| MockExecutor::instant())
        .external_commands(rx)
        .on_progress(|progress| assert_eq!(progress.target_rps, 0.0))
        .run()
        .unwrap();
    assert_eq!(result.total_requests, 0);
}

/// Like on an agent, which gets its rate from the leader.
#[test]
fn a_rate_that_was_held_before_the_start_applies_from_the_start() {
    let (tx, rx) = flume::unbounded();
    tx.send(WorkerCommand::Hold(HoldCommand::Hold(100.0)))
        .unwrap();
    let result = http_test(one_second_at(0.0), |_| MockExecutor::instant())
        .external_commands(rx)
        .run()
        .unwrap();
    let dropped = result.saturation.backpressure_drops;
    assert_eq!(result.total_requests + dropped, 100);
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
    let config = TestConfig {
        duration: Duration::from_secs(2),
        warmup: Some(Duration::from_secs(1)),
        ..one_second_at(100.0)
    };
    // Requests started during the warmup complete after it.
    let result = run_test(config, |_| {
        MockExecutor::with_latency(Duration::from_millis(300))
    })
    .unwrap();
    assert_eq!(result.total_requests, 100);
    assert_near(result.duration.as_secs_f64(), 1.0, 0.2);
    assert_near(result.request_rate, 100.0, 20.0);
}

#[test]
fn a_warmup_as_long_as_the_test_is_rejected() {
    let config = TestConfig {
        warmup: Some(Duration::from_secs(1)),
        ..one_second_at(100.0)
    };
    let error = run_test(config, |_| MockExecutor::instant()).unwrap_err();
    assert!(matches!(error, NetAnvilError::Config(_)), "{error}");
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
    let start = Instant::now();
    // All of them are due long before the coordinator hears of the first one.
    let result = run_test(config(1000.0), |_| MockExecutor::instant()).unwrap();
    assert_eq!(result.total_requests, 50);
    assert!(start.elapsed() < Duration::from_secs(2));
    // The time in which nothing was sent any more does not count.
    let rate = result.request_rate;
    assert!((600.0..=1010.0).contains(&rate), "{rate}");
    assert!(result.saturation.rate_achievement > 0.8);

    // The warmup is not part of the 50.
    let warmup = TestConfig {
        warmup: Some(Duration::from_millis(300)),
        ..config(1000.0)
    };
    let result = run_test(warmup, |_| MockExecutor::instant()).unwrap();
    assert_eq!(result.total_requests, 50);
}

/// Merging one takes long, and a limit does not need it.
#[test]
fn limits_do_not_cause_more_snapshots() {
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
    // At most three on time, and one at the end of the sending. With one for each
    // check there would be about ten.
    assert!((1..=4).contains(&merged.get()), "{}", merged.get());
}

/// The last request belongs to the time until the next one would be due.
#[test]
fn a_few_requests_have_the_rate_at_which_they_were_sent() {
    let config = |duration| TestConfig {
        max_requests: Some(3),
        duration,
        ..an_hour_at(4.0)
    };
    let result = run_test(config(Duration::from_secs(3600)), |_| {
        MockExecutor::instant()
    })
    .unwrap();
    assert_eq!(result.total_requests, 3);
    assert_near(result.duration.as_secs_f64(), 0.75, 0.01);
    assert_near(result.last_sent.as_secs_f64(), 0.5, 0.05);
    assert_near(result.request_rate, 4.0, 0.05);
    assert_near(result.saturation.rate_achievement, 1.0, 0.02);

    // Not longer than the test could have been.
    let duration = Duration::from_millis(600);
    let result = run_test(config(duration), |_| MockExecutor::instant()).unwrap();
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
        duration: Duration::from_millis(20),
        ..an_hour_at(1000.0)
    };
    for config in [by_requests, by_time] {
        let config = TestConfig { cores: 1, ..config };
        let pause = Duration::from_millis(10);
        let result = http_test(config, |_| MockExecutor::instant())
            .generator_factory(Box::new(move |_| {
                generator(move |_| {
                    std::thread::sleep(pause);
                    Ok(())
                })
            }))
            .run()
            .unwrap();
        assert_eq!(result.total_requests, 20);
        assert!(result.duration >= 19 * pause, "{:?}", result.duration);
    }
}

/// A request that could not be generated is not one of them.
#[test]
fn a_limited_number_of_requests_does_not_include_generator_errors() {
    let config = TestConfig {
        max_requests: Some(50),
        cores: 1,
        // Would end the test without them, too, but with fewer requests.
        duration: Duration::from_secs(5),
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
    assert!(result.generator_errors >= 49);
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

fn assert_near(value: f64, expected: f64, tolerance: f64) {
    let near = (value - expected).abs() <= tolerance;
    assert!(near, "{value} instead of {expected}");
}

#[test]
fn requests_that_were_not_sent_are_replaced_at_once() {
    let config = TestConfig {
        max_requests: Some(50),
        max_in_flight: 2.into(),
        ..an_hour_at(10_000.0)
    };
    // 200 per second are possible.
    let latency = Duration::from_millis(10);
    let result = run_test(config, move |_| MockExecutor::with_latency(latency)).unwrap();
    assert!(result.saturation.in_flight_drops > 100);
    assert_eq!(result.total_requests, 50);
    let duration = result.duration;
    assert!(duration < Duration::from_secs(1), "{duration:?}");
}

/// The timer cannot keep up with this rate. The result must not claim more than
/// the limit on requests in flight makes possible.
#[test]
fn an_overloaded_timer_does_not_make_the_rate_look_higher() {
    let config = TestConfig {
        max_requests: Some(300),
        cores: 1,
        max_in_flight: 5.into(),
        ..an_hour_at(5_000_000.0)
    };
    let latency = Duration::from_millis(20);
    let result = run_test(config, move |_| MockExecutor::with_latency(latency)).unwrap();
    assert_eq!(result.total_requests, 300);
    // 5 every 20 ms, and the last ones are only sent, not answered.
    let least = latency * (300 / 5 - 1);
    assert!(result.duration >= least, "{:?}", result.duration);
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
    let start = Instant::now();
    let error = http_test(an_hour_at(100.0), |_| MockExecutor::instant())
        .event_recorder_factory(Box::new(|_| Box::new(PanickingRecorder)))
        .run()
        .unwrap_err();
    assert!(error.to_string().contains("deliberate panic"), "{error}");
    assert!(start.elapsed() < Duration::from_secs(10));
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
    // The log covers the warmup, too.
    let config = TestConfig {
        warmup: Some(Duration::from_secs(1)),
        duration: Duration::from_secs(2),
        ..one_second_at(100.0)
    };
    let result = http_test(config, |_| MockExecutor::instant())
        .event_recorder_factory(Box::new(|_| Box::<ForgetfulRecorder>::default()))
        .run()
        .unwrap();
    assert_eq!((result.total_requests, result.event_log_drops), (100, 100));
}

// ---------------------------------------------------------------------------
// Closing connections
// ---------------------------------------------------------------------------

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
        drain_timeout: Some(Duration::from_millis(500)),
        ..one_second_at(50.0)
    };
    let result = run_test(config, |_| {
        netanvil_http::HttpExecutor::with_timeout(Duration::from_secs(60))
    })
    .unwrap();

    let mut open = 0;
    let mut total = 0;
    while let Ok(change) = connections.recv_timeout(Duration::from_secs(2)) {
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

#[test]
fn released_controller_continues_from_the_held_rate() {
    use netanvil_types::HoldCommand;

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
        duration: Duration::from_secs(8),
        rate,
        cores: 1,
        control_interval: Duration::from_secs(1),
        ..Default::default()
    };

    let (tx, rx) = flume::unbounded();
    let targets = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let seen = targets.clone();
    // Commands are sent from the progress callback, so they do not depend on
    // timing: hold after the 2nd tick, release after the 4th.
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

    let targets = targets.borrow();
    assert!(targets[1] < 150.0, "{targets:?}");
    assert_eq!(targets[3], 1000.0, "{targets:?}");
    assert!((950.0..1200.0).contains(&targets[5]), "{targets:?}");
    assert!(result.total_requests > 0);
    // For two ticks.
    let note = "somebody held the rate at 1000 requests/s for ";
    assert_held(&result, note, 1.5);
}

#[test]
fn invalid_rate_config_is_an_error_before_anything_runs() {
    let config = TestConfig {
        targets: vec!["http://mock.test/".into()],
        duration: Duration::from_secs(60),
        rate: RateConfig::Step { steps: vec![] },
        cores: 1,
        ..Default::default()
    };
    let started = std::time::Instant::now();
    let error = run_test(config, |_| MockExecutor::instant()).unwrap_err();
    assert!(error.to_string().contains("steps"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(5));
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
        if self.first.get_or_init(Instant::now).elapsed() > self.healthy_for {
            std::future::pending::<()>().await;
        }
        MockExecutor::instant().execute(spec, context).await
    }
}

#[test]
fn a_server_that_stalls_halfway_is_noticed_during_and_after_the_test() {
    use netanvil_types::{SaturationAssessment, ServerSignal};

    let config = TestConfig {
        duration: Duration::from_secs(4),
        control_interval: Duration::from_secs(1),
        drain_timeout: Some(Duration::from_millis(100)),
        ..one_second_at(200.0)
    };
    let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let ticks = seen.clone();
    let result = http_test(config, |_| StallingExecutor {
        healthy_for: Duration::from_millis(1500),
        first: Default::default(),
    })
    .on_progress(move |p| ticks.borrow_mut().push(p.saturation.server_signals.clone()))
    .run()
    .unwrap();

    assert_eq!(result.total_errors, 0, "{:?}", result.counts);
    assert_eq!(result.saturation.server_signals, [ServerSignal::Unfinished]);
    assert_ne!(result.saturation.assessment, SaturationAssessment::Healthy);
    let ticks = seen.borrow();
    assert!(ticks[0].is_empty(), "{ticks:?}");
    assert_eq!(*ticks.last().unwrap(), [ServerSignal::NoResponses]);
}

/// Its call number 100 takes very long, as in a plugin with an endless loop.
struct SlowGenerator(u32);

impl RequestGenerator for SlowGenerator {
    type Spec = HttpRequestSpec;

    fn generate(&mut self, _context: &RequestContext) -> Result<HttpRequestSpec, GenerateError> {
        self.0 += 1;
        if self.0 == 100 {
            std::thread::sleep(Duration::from_secs(6));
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
    use netanvil_types::{ClientSignal, ServerSignal};

    let mut config = TestConfig {
        duration: Duration::from_secs(9),
        control_interval: Duration::from_secs(1),
        ..one_second_at(200.0)
    };
    // They seem to be in flight for as long as the generator hangs.
    config.max_in_flight = 2.into();
    let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let ticks = seen.clone();
    let latency = Duration::from_millis(5);
    let result = http_test(config, move |_| MockExecutor::with_latency(latency))
        .generator_factory(Box::new(|_| Box::new(SlowGenerator(0))))
        .on_progress(move |p| ticks.borrow_mut().push(p.saturation.clone()))
        .run()
        .unwrap();
    let ticks = seen.borrow();
    let hanging = ClientSignal::UnresponsiveWorker;
    let hung = ticks.iter().filter(|t| t.client_signals.contains(&hanging));
    assert!(hung.count() >= 3, "{ticks:?}");
    let blames = |t: &netanvil_types::SaturationInfo| {
        let expected = [ServerSignal::NoResponses, ServerSignal::SlowResponses];
        t.server_signals.iter().any(|s| expected.contains(s))
    };
    assert!(!ticks.iter().any(blames), "{ticks:?}");
    let end = result.saturation;
    assert!(end.client_signals.contains(&hanging), "{end:?}");
    assert!(!blames(&end), "{end:?}");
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

#[test]
fn request_ids_are_unique_across_the_workers_of_a_test() {
    // More workers than CPUs, so that some of them share one.
    let cores = std::thread::available_parallelism().unwrap().get() + 2;
    let config = TestConfig {
        targets: vec!["http://mock.test/".into()],
        duration: Duration::from_secs(1),
        rate: RateConfig::Static {
            rps: 20.0 * cores as f64,
        },
        cores,
        ..Default::default()
    };
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = seen.clone();

    run_test(config, move |_| RecordingExecutor(record.clone())).unwrap();

    let seen = seen.lock().unwrap();
    let workers: HashSet<usize> = seen.iter().map(|&(core, _)| core).collect();
    assert_eq!(workers.len(), cores, "every worker sends requests");
    let ids: HashSet<u64> = seen.iter().map(|&(_, id)| id).collect();
    assert_eq!(ids.len(), seen.len(), "request IDs were reused");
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
        duration: Duration::from_secs(3),
        rate: RateConfig::Static { rps: 5_000_000.0 },
        cores: 1,
        ..Default::default()
    };
    let test = std::thread::spawn(|| run_test(config, |_| MockExecutor::instant()));
    std::thread::sleep(Duration::from_secs(1));
    let start = Instant::now();
    let (before, is_real_time) = timer_thread_usage().expect("the timer runs");
    assert!(is_real_time, "no right to use real-time priority");
    std::thread::sleep(Duration::from_millis(1500));
    let elapsed = start.elapsed();
    let (after, _) = timer_thread_usage().expect("the timer still runs");
    test.join().unwrap().unwrap();
    let awake = (after - before).as_secs_f64() / elapsed.as_secs_f64();
    assert!(awake < 0.93, "awake {awake:.3} of the time");
}
