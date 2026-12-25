//! Requests are handed to the workers before they are due. Whatever happens in
//! between, each one that was due has to be in the result, once.

mod common;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::http_test;
use netanvil_core::{TestResult, WorkerCommand};
use netanvil_types::{
    ExecutionResult, HttpRequestSpec, RateConfig, RequestContext, RequestExecutor, SchedulerConfig,
    TestConfig, TimingBreakdown,
};

/// Answers at once. Blocks the whole worker 0 once, from the first request that
/// is due after `block.0` on.
struct Blocking {
    block: Option<(Duration, Duration)>,
    first: Arc<std::sync::OnceLock<Instant>>,
    has_blocked: Arc<AtomicBool>,
    too_early: Arc<AtomicU64>,
    /// When the last request of worker 1 was due, in ns after the first of all.
    last_of_worker_1: Arc<AtomicU64>,
}

impl RequestExecutor for Blocking {
    type Spec = HttpRequestSpec;
    type PacketSource = netanvil_types::NoopPacketSource;

    async fn execute(&self, _spec: &HttpRequestSpec, context: &RequestContext) -> ExecutionResult {
        let first = *self.first.get_or_init(|| context.intended_time);
        if Instant::now() < context.intended_time || context.actual_time < context.intended_time {
            self.too_early.fetch_add(1, Ordering::Relaxed);
        }
        if context.core_id == 1 {
            let due = context.intended_time.saturating_duration_since(first);
            self.last_of_worker_1
                .fetch_max(due.as_nanos() as u64, Ordering::Relaxed);
        }
        if let Some((after, length)) = self.block {
            let is_time = context.core_id == 0 && context.intended_time >= first + after;
            if is_time && !self.has_blocked.swap(true, Ordering::Relaxed) {
                std::thread::sleep(length);
            }
        }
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

fn two_workers(rps: f64, duration: Duration) -> TestConfig {
    TestConfig {
        targets: vec!["http://mock.test/".into()],
        duration,
        rate: RateConfig::Static { rps },
        num_cores: 2,
        control_interval: Duration::from_secs(1),
        ..Default::default()
    }
}

struct Outcome {
    result: TestResult,
    /// The highest number of drops that the progress has shown while it ran.
    shown_drops: u64,
    last_of_worker_1: Duration,
}

/// Runs the test, and sends the commands at their times after it was started.
fn run(
    config: TestConfig,
    block: Option<(Duration, Duration)>,
    commands: Vec<(Duration, WorkerCommand)>,
) -> Outcome {
    let too_early = Arc::new(AtomicU64::new(0));
    let last_of_worker_1 = Arc::new(AtomicU64::new(0));
    let executor = {
        let (too_early, last_of_worker_1) = (too_early.clone(), last_of_worker_1.clone());
        let (first, has_blocked) = (Arc::default(), Arc::default());
        move |_| Blocking {
            block,
            first: Arc::clone(&first),
            has_blocked: Arc::clone(&has_blocked),
            too_early: too_early.clone(),
            last_of_worker_1: last_of_worker_1.clone(),
        }
    };
    let (command_tx, command_rx) = flume::unbounded();
    let sender = std::thread::spawn(move || {
        let start = Instant::now();
        for (at, command) in commands {
            std::thread::sleep(at.saturating_sub(start.elapsed()));
            let _ = command_tx.send(command);
        }
        // Kept open for as long as the test may need it.
        command_tx
    });
    let shown = Arc::new(AtomicU64::new(0));
    let seen = shown.clone();
    let result = http_test(config, executor)
        .external_commands(command_rx)
        .on_progress(move |update| {
            seen.fetch_max(update.backpressure_drops, Ordering::Relaxed);
        })
        .run()
        .unwrap();
    drop(sender.join());
    assert_eq!(
        too_early.load(Ordering::Relaxed),
        0,
        "requests before their time"
    );
    Outcome {
        result,
        shown_drops: shown.load(Ordering::Relaxed),
        last_of_worker_1: Duration::from_nanos(last_of_worker_1.load(Ordering::Relaxed)),
    }
}

/// Requests with any outcome.
fn all(result: &TestResult) -> u64 {
    result.total_requests
        + result.abandoned_requests
        + result.saturation.backpressure_drops
        + result.saturation.in_flight_drops
}

const SECOND: Duration = Duration::from_secs(1);

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

#[test]
fn every_request_that_was_due_is_counted_at_any_rate() {
    for (rps, due) in [(3.0, 6), (500.0, 1000), (20_000.0, 40_000)] {
        let result = run(two_workers(rps, 2 * SECOND), None, vec![]).result;
        assert_eq!(all(&result), due, "at {rps}: {result:?}");
    }
}

#[test]
fn poisson_schedules_are_the_same_whenever_requests_are_handed_out() {
    let config = || TestConfig {
        scheduler: SchedulerConfig::Poisson { seed: Some(7) },
        ..two_workers(2000.0, SECOND)
    };
    let first = run(config(), None, vec![]).result;
    let second = run(config(), Some((ms(300), ms(50))), vec![]).result;
    assert_eq!(all(&first), all(&second));
    assert!((1800..2200).contains(&all(&first)));
}

#[test]
fn nothing_is_lost_while_a_worker_is_stuck() {
    // For the longer one, the channel is too small: 1500 of its requests are due.
    for (block, may_drop) in [(ms(50), false), (ms(300), true)] {
        let config = two_workers(10_000.0, 2 * SECOND);
        let result = run(config, Some((ms(500), block)), vec![]).result;
        assert_eq!(all(&result), 20_000, "{result:?}");
        // At least what did not fit. A busy machine can add to it.
        let least = if may_drop { 1500 - 1100 } else { 0 };
        assert!(result.saturation.backpressure_drops >= least, "{result:?}");
    }
}

#[test]
fn drops_are_visible_while_the_worker_is_still_stuck() {
    let config = two_workers(10_000.0, 4 * SECOND);
    // Until after the test. Only the timer knows what happens to its requests.
    let outcome = run(config, Some((ms(200), ms(4500))), vec![]);
    assert_eq!(all(&outcome.result), 40_000, "{:?}", outcome.result);
    let shown = outcome.shown_drops;
    assert!(shown > 5_000, "{shown}");
    // The other one can only drop some if this machine is very busy.
    let saturation = &outcome.result.saturation;
    assert_eq!(saturation.workers_behind, Some(1), "{saturation:?}");
    let worst = &saturation.worst_workers[0];
    assert_eq!(worst.worker, 0);
    assert_eq!(worst.requests_due, 20_000);
    assert!(worst.backpressure_drops > 5_000, "{saturation:?}");
}

/// When the test stops is not known exactly, but the last request of the worker
/// that is not stuck shows it. As many are due for the other one.
///
/// If that worker is late when the test is stopped, it abandons its last requests
/// and does not show the end. Then only the lower limit is certain, and there is
/// another run.
#[test]
fn a_stop_while_a_worker_is_stuck_loses_nothing() {
    // A stuck worker abandons what fits into its channel, and the next request, which
    // it has already taken out.
    for (block, abandoned) in [(None, 0), (Some((ms(500), ms(2000))), 1025)] {
        let mut is_certain = false;
        for _ in 0..20 {
            let config = two_workers(4_000.0, 60 * SECOND);
            let outcome = run(config, block, vec![(ms(1500), WorkerCommand::Stop)]);
            let of_one = 2_000.0 * outcome.last_of_worker_1.as_secs_f64();
            let result = &outcome.result;
            // Differs from a whole number only by a rounding error.
            let more = (all(result) as f64 - 2.0 * of_one).round();
            // One of each at the start and at the end.
            assert!(more >= -3.0, "{more} more, {result:?}");
            is_certain = result.abandoned_requests <= abandoned;
            if is_certain {
                assert!(more <= 3.0, "{more} more, {result:?}");
                break;
            }
        }
        assert!(is_certain, "this machine is too busy to tell");
    }
}

#[test]
fn a_stuck_worker_sends_the_rest_if_the_load_ended_elsewhere() {
    let config = TestConfig {
        drain_timeout: Some(60 * SECOND),
        ..two_workers(400.0, 60 * SECOND)
    };
    let end = vec![(ms(1500), WorkerCommand::EndLoad)];
    let result = run(config, Some((ms(500), ms(2000))), end).result;
    assert_eq!((result.abandoned_requests, &result.incomplete), (0, &None));
    // Everything until the end, also that of the worker that was stuck.
    assert!(result.total_requests >= 550, "{result:?}");
}

#[test]
fn a_limited_number_of_requests_is_exact_even_if_a_worker_is_stuck() {
    let config = TestConfig {
        max_requests: Some(6_000),
        ..two_workers(10_000.0, 60 * SECOND)
    };
    let result = run(config, Some((ms(200), ms(300))), vec![]).result;
    assert_eq!(result.total_requests + result.abandoned_requests, 6_000);
}

#[test]
fn the_reserve_of_the_timer_and_the_price_of_spinning_are_in_the_result() {
    let config = |spin| TestConfig {
        spin,
        ..two_workers(200.0, SECOND)
    };
    let result = run(config(false), None, vec![]).result;
    let info = &result.saturation;
    assert_eq!(info.spin_ratio, 0.0);
    assert!(info.handout_lead_mean_ns.unwrap() <= 1_000_000);
    let parts = info.timer_delay_mean_ns + info.worker_delay_mean_ns + info.task_delay_mean_ns;
    // Each mean is rounded down.
    assert!(
        (parts..=parts + 3).contains(&info.scheduling_delay_mean_ns),
        "{info:?}"
    );
    assert_eq!(result.workers, 2);
    // Two requests per 10 ms and at most 0.1 ms each, for both workers.
    let result = run(config(true), None, vec![]).result;
    assert!(result.saturation.spin_ratio < 0.05, "{result:?}");
}
