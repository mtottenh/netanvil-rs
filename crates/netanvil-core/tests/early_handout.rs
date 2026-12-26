//! Requests are handed to the workers before they are due. Whatever happens in
//! between, each one that was due has to be in the result, once.
//!
//! The engine runs on the thread of the test, on a simulated clock
//! (`netanvil_clock::sim`): the timer thread and the workers are tasks of that
//! thread. A worker is stuck when its executor keeps the thread, which there
//! means that this worker computes for so long while the others go on. So it
//! is known when each request is handed out and started, and what the tests
//! count is exact. Only the last test is about what the machine does itself,
//! and on the real clock.

mod common;

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use common::http_test;
use netanvil_clock::sim::Sim;
use netanvil_core::{TestResult, WorkerCommand};
use netanvil_types::{
    ExecutionResult, HttpRequestSpec, RateConfig, RequestContext, RequestExecutor, SchedulerConfig,
    TestConfig, TimingBreakdown, WorkerDrops,
};

/// A request that an executor got. The times are from when the first request
/// of all was due, which is the start of the schedule unless that is random.
#[derive(Debug, Clone, Copy)]
struct Start {
    worker: usize,
    due: Duration,
    /// When its worker took it.
    started: Duration,
    /// How long before it was due the timer handed it out.
    lead: Duration,
}

/// What the executors of all workers share.
#[derive(Default)]
struct Seen {
    /// When the first request was due.
    first: OnceLock<Instant>,
    has_blocked: AtomicBool,
    too_early: AtomicU64,
    starts: Mutex<Vec<Start>>,
}

/// Answers at once. Keeps the whole worker 0 busy once, from the first request
/// that is due after `block.0` on.
struct Blocking {
    block: Option<(Duration, Duration)>,
    seen: Arc<Seen>,
}

impl RequestExecutor for Blocking {
    type Spec = HttpRequestSpec;
    type PacketSource = netanvil_types::NoopPacketSource;

    async fn execute(&self, _spec: &HttpRequestSpec, context: &RequestContext) -> ExecutionResult {
        let seen = &self.seen;
        let due = context.intended_time;
        let first = *seen.first.get_or_init(|| due);
        if netanvil_clock::now() < due || context.actual_time < due {
            seen.too_early.fetch_add(1, Ordering::Relaxed);
        }
        seen.starts.lock().unwrap().push(Start {
            worker: context.core_id,
            due: due.saturating_duration_since(first),
            started: context.actual_time.saturating_duration_since(first),
            lead: due.saturating_duration_since(context.sent_time),
        });
        if let Some((after, length)) = self.block {
            let is_time = context.core_id == 0 && due >= first + after;
            if is_time && !seen.has_blocked.swap(true, Ordering::Relaxed) {
                // In a task of a simulation, the worker computes for so long.
                netanvil_clock::blocking::sleep(length);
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
        cores: 2,
        control_interval: Duration::from_secs(1),
        ..Default::default()
    }
}

struct Outcome {
    result: TestResult,
    /// The drops that the progress has shown while the test ran, tick by tick.
    shown_drops: Vec<u64>,
    /// In the order in which the executors got them.
    starts: Vec<Start>,
    /// How long the engine ran, by the clock of the thread.
    took: Duration,
}

/// Runs the test on the clock that this thread has.
fn run_engine(
    config: TestConfig,
    block: Option<(Duration, Duration)>,
    commands: flume::Receiver<WorkerCommand>,
) -> Outcome {
    let seen = Arc::new(Seen::default());
    let executor = {
        let seen = seen.clone();
        move |_| Blocking {
            block,
            seen: seen.clone(),
        }
    };
    let shown = Rc::new(RefCell::new(Vec::new()));
    let ticks = shown.clone();
    let before = netanvil_clock::now();
    let result = http_test(config, executor)
        .external_commands(commands)
        .on_progress(move |update| ticks.borrow_mut().push(update.backpressure_drops))
        .run()
        .unwrap();
    let took = netanvil_clock::since(before);
    assert_eq!(
        seen.too_early.load(Ordering::Relaxed),
        0,
        "requests before their time"
    );
    let starts = seen.starts.lock().unwrap().clone();
    Outcome {
        result,
        shown_drops: shown.take(),
        starts,
        took,
    }
}

/// Runs the test on a simulated clock of its own, and sends the commands at
/// their times after it was started.
fn run(
    config: TestConfig,
    block: Option<(Duration, Duration)>,
    commands: Vec<(Duration, WorkerCommand)>,
) -> Outcome {
    let sim = Sim::start();
    // Kept open for as long as the test may need it.
    let (command_tx, command_rx) = flume::unbounded();
    for (at, command) in commands {
        let command_tx = command_tx.clone();
        sim.at(at, move || {
            let _ = command_tx.send(command);
        });
    }
    run_engine(config, block, command_rx)
}

/// Requests with any outcome.
fn all(result: &TestResult) -> u64 {
    result.total_requests
        + result.abandoned_requests
        + result.saturation.backpressure_drops
        + result.saturation.in_flight_drops
}

/// The requests that were not started when they were due: their worker, when
/// they were due, and when they were started.
fn late(starts: &[Start]) -> Vec<(usize, Duration, Duration)> {
    let late = starts.iter().filter(|start| start.started != start.due);
    late.map(|start| (start.worker, start.due, start.started))
        .collect()
}

/// When the requests that a worker has started were due.
fn due(starts: &[Start], worker: usize) -> Vec<Duration> {
    let own = starts.iter().filter(|start| start.worker == worker);
    own.map(|start| start.due).collect()
}

const SECOND: Duration = Duration::from_secs(1);

/// The schedule starts this long after the engine, which is ready at once: its
/// `START_LEAD`.
const START: Duration = Duration::from_millis(5);

/// What a worker takes to end when it has nothing left to do: `CLOSE_TURNS`
/// times `CLOSE_TURN` of the worker.
const CLOSING: Duration = Duration::from_millis(20);

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn us(n: u64) -> Duration {
    Duration::from_micros(n)
}

/// The timer wakes up a millisecond before a request is due, and has a round
/// every 250 us from then on. A round hands out what is due less than a
/// millisecond later. So a request that the timer has waited for is handed out
/// in the second round, 750 us before it is due. At the highest rate here, one
/// is due every 50 us, the rounds never end, and each one hands out five.
#[test]
fn every_request_that_was_due_is_counted_at_any_rate() {
    for (rps, due, leads, mean_lead) in [
        (3.0, 6, vec![750], 750_000),
        (500.0, 1000, vec![750], 750_000),
        (20_000.0, 40_000, vec![750, 800, 850, 900, 950], 850_000),
    ] {
        let outcome = run(two_workers(rps, 2 * SECOND), None, vec![]);
        let result = &outcome.result;
        assert_eq!(result.total_requests, due, "at {rps}: {result:?}");
        assert_eq!(all(result), due, "at {rps}: {result:?}");
        // Each one was started at the instant at which it was due.
        assert_eq!(late(&outcome.starts), [], "at {rps}");
        let seen: BTreeSet<_> = outcome.starts.iter().map(|start| start.lead).collect();
        assert_eq!(seen, leads.into_iter().map(us).collect(), "at {rps}");
        // The result tells the reserve that the timer had.
        let info = &result.saturation;
        assert_eq!(info.handout_lead_mean_ns, Some(mean_lead), "at {rps}");
        assert_eq!(info.scheduling_delay_max_ns, 0, "at {rps}");
    }
}

#[test]
fn poisson_schedules_are_the_same_whenever_requests_are_handed_out() {
    let config = || TestConfig {
        scheduler: SchedulerConfig::Poisson { seed: Some(7) },
        ..two_workers(2000.0, SECOND)
    };
    let first = run(config(), None, vec![]);
    let second = run(config(), Some((ms(300), ms(50))), vec![]);
    // The mean is 2000. Which number it is depends on the seed only, and on
    // the generator of random numbers (`SmallRng` of a 64-bit machine).
    assert_eq!(first.result.total_requests, 1983);
    assert_eq!(all(&first.result), 1983);
    assert_eq!(second.result.total_requests, 1983);
    assert_eq!(all(&second.result), 1983);
    // Not only as many: the same.
    let schedule = due(&first.starts, 0);
    assert_eq!(due(&second.starts, 0), schedule);
    assert_eq!(due(&second.starts, 1), due(&first.starts, 1));

    // They differ in when the requests were started. Those that were due while
    // the worker was stuck had been handed out, and waited until it was free.
    assert_eq!(late(&first.starts), []);
    let stuck_at = *schedule.iter().find(|due| **due >= ms(300)).unwrap();
    let free_at = stuck_at + ms(50);
    // Not the one that the worker was stuck with.
    let meanwhile = |due: &&Duration| stuck_at < **due && **due < free_at;
    let waited = schedule.iter().filter(meanwhile);
    let waited: Vec<_> = waited.map(|due| (0, *due, free_at)).collect();
    assert_eq!(late(&second.starts), waited);
    // The worker has 1000 per second on average. As above.
    assert_eq!(waited.len(), 53);
}

/// Each worker has a request every 200 us.
#[test]
fn nothing_is_lost_while_a_worker_is_stuck() {
    let stuck_for = |block| {
        let config = two_workers(10_000.0, 2 * SECOND);
        run(config, Some((ms(500), block)), vec![])
    };
    let outcome = stuck_for(ms(50));
    let result = &outcome.result;
    assert_eq!(result.total_requests, 20_000, "{result:?}");
    assert_eq!(all(result), 20_000, "{result:?}");
    // The 249 that are due meanwhile wait for the worker, and are started when
    // it is free again. The next one is due at that instant.
    let waited = (1..250).map(|i| (0, ms(500) + i * us(200), ms(550)));
    let waited: Vec<_> = waited.collect();
    assert_eq!(late(&outcome.starts), waited);

    // For the longer one, the channel is too small: 1500 of its requests are due.
    let outcome = stuck_for(ms(300));
    let result = &outcome.result;
    assert_eq!(all(result), 20_000, "{result:?}");
    // 1025 of them wait for the worker: the next one, which it has taken out
    // already, and a full channel.
    let waited = (1..=1025).map(|i| (0, ms(500) + i * us(200), ms(800)));
    let mut waited: Vec<_> = waited.collect();
    // The timer drops the others when they are due. The last one is due at the
    // instant at which the worker is free again. The timer has a round then,
    // and its turn comes first.
    assert_eq!(result.saturation.backpressure_drops, 1500 - 1025);
    assert_eq!(result.total_requests, 20_000 - 475);
    // In that round, the channel is still full for the request that is due
    // 200 us later. It is kept for the next round, which is 250 us later.
    waited.push((0, ms(800) + us(200), ms(800) + us(250)));
    assert_eq!(late(&outcome.starts), waited);
}

/// The worker has 1001 of its 20,000 requests behind it when it gets stuck,
/// and 1025 more are waiting for it when its channel is full.
#[test]
fn drops_are_visible_while_the_worker_is_still_stuck() {
    let config = two_workers(10_000.0, 4 * SECOND);
    // Until after the test. Only the timer knows what happens to its requests.
    let outcome = run(config, Some((ms(200), ms(4500))), vec![]);
    let result = &outcome.result;
    assert_eq!(all(result), 40_000, "{result:?}");
    // The progress shows each second what the timer has dropped: all others
    // that were due for this worker until then. That includes the one that is
    // due at that instant, unless the test is over then.
    let shown = [5001, 10_001, 15_001, 20_000].map(|due| due - 1001 - 1025);
    assert_eq!(outcome.shown_drops, shown);
    // The other worker has dropped nothing.
    let saturation = &result.saturation;
    assert_eq!(saturation.backpressure_drops, 17_974);
    assert_eq!(saturation.workers_behind, Some(1), "{saturation:?}");
    let worst = WorkerDrops {
        worker: 0,
        cpu: None,
        requests_due: 20_000,
        backpressure_drops: 17_974,
    };
    assert_eq!(saturation.worst_workers, [worst]);

    // The worker is free 700 ms after the test, and sends what has waited for
    // it. The engine has waited for that.
    assert_eq!(result.total_requests, 20_000 + 1001 + 1025);
    let waited = (1..=1025).map(|i| (0, ms(200) + i * us(200), ms(4700)));
    let waited: Vec<_> = waited.collect();
    assert_eq!(late(&outcome.starts), waited);
    assert_eq!(outcome.took, START + ms(4700) + CLOSING);
}

/// The two workers have a request every 250 us in turn, worker 0 first. The
/// test is stopped 1495 ms after the first one. What the timer has handed out
/// by then counts: its last round was 250 us before, and handed out the
/// request that was due 750 us later.
#[test]
fn a_stop_while_a_worker_is_stuck_loses_nothing() {
    let stopped = |block| {
        let config = two_workers(4_000.0, 60 * SECOND);
        run(config, block, vec![(ms(1500), WorkerCommand::Stop)])
    };
    let outcome = stopped(None);
    let result = &outcome.result;
    // All until 500 us after the stop, when the last one is due for worker 0.
    assert_eq!(due(&outcome.starts, 0).last(), Some(&us(1_495_500)));
    assert_eq!(due(&outcome.starts, 1).last(), Some(&us(1_495_250)));
    assert_eq!(result.total_requests, 2992 + 2991, "{result:?}");
    assert_eq!(all(result), 2992 + 2991, "{result:?}");
    assert_eq!(late(&outcome.starts), []);
    assert_eq!(outcome.took, START + us(1_495_500) + CLOSING);

    // Worker 0 is stuck from 500 ms on, until after the stop.
    let outcome = stopped(Some((ms(500), ms(2000))));
    let result = &outcome.result;
    // For the other worker, nothing is different.
    assert_eq!(due(&outcome.starts, 1).len(), 2991);
    assert_eq!(due(&outcome.starts, 0).len(), 1001);
    assert_eq!(result.total_requests, 2991 + 1001, "{result:?}");
    // A stuck worker abandons what fits into its channel, and the next request,
    // which it has already taken out.
    assert_eq!(result.abandoned_requests, 1025, "{result:?}");
    // The timer has dropped the others that were due before the stop: one
    // every 500 us from 1013 ms on.
    assert_eq!(result.saturation.backpressure_drops, 964, "{result:?}");
    // Nothing was handed out early to a worker whose channel is full. So the
    // two that were due for it at the stop and after it are not part of the
    // test.
    assert_eq!(all(result), 2991 + 2990, "{result:?}");
    // The engine has waited for the worker to say what it has abandoned.
    assert_eq!(outcome.took, START + ms(2500) + CLOSING);
}

/// Each worker has a request every 5 ms.
#[test]
fn a_stuck_worker_sends_the_rest_if_the_load_ended_elsewhere() {
    let config = TestConfig {
        drain_timeout: Some(60 * SECOND),
        ..two_workers(400.0, 60 * SECOND)
    };
    let end = vec![(ms(1500), WorkerCommand::EndLoad)];
    let outcome = run(config, Some((ms(500), ms(2000))), end);
    let result = &outcome.result;
    assert_eq!((result.abandoned_requests, &result.incomplete), (0, &None));
    // Everything until the end, 1495 ms after the first request, also that of
    // the worker that was stuck. Its request that was due at the end had been
    // handed out. The next one of the other worker would have been due 2.5 ms
    // later.
    assert_eq!(result.total_requests, 300 + 299, "{result:?}");
    // The worker has sent the rest when it was free again.
    let waited: Vec<_> = (101..300).map(|i| (0, i * ms(5), ms(2500))).collect();
    assert_eq!(late(&outcome.starts), waited);
    assert_eq!(outcome.took, START + ms(2500) + CLOSING);
}

#[test]
fn a_limited_number_of_requests_is_exact_even_if_a_worker_is_stuck() {
    let config = TestConfig {
        max_requests: Some(6_000),
        ..two_workers(10_000.0, 60 * SECOND)
    };
    let result = run(config, Some((ms(200), ms(300))), vec![]).result;
    assert_eq!(result.total_requests, 6_000, "{result:?}");
    assert_eq!(result.abandoned_requests, 0, "{result:?}");
    // What the timer has dropped is not one of them: of the 1500 that were due
    // while the worker was stuck, those that did not wait for it.
    assert_eq!(result.saturation.backpressure_drops, 1500 - 1025);
    // So it took as long as 6475 requests take.
    assert_eq!(result.duration, us(647_500));
}

#[test]
fn the_reserve_of_the_timer_and_the_price_of_spinning_are_in_the_result() {
    let config = |spin| TestConfig {
        spin,
        ..two_workers(200.0, SECOND)
    };
    // Kept open for as long as the test may need it.
    let (_command_tx, command_rx) = flume::unbounded();
    let on_this_machine = |spin| run_engine(config(spin), None, command_rx.clone()).result;
    let result = on_this_machine(false);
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
    let result = on_this_machine(true);
    assert!(result.saturation.spin_ratio < 0.05, "{result:?}");
}
