//! Behavioral tests for the I/O worker loop.
//!
//! These tests validate the I/O worker in isolation by manually driving
//! the fire channel (no timer thread). They are the timer-thread-architecture
//! equivalents of the old worker_behavior.rs tests.
//!
//! The worker runs in an event loop on the thread of the test, on a simulated
//! clock (`netanvil_clock::sim`). What the timer thread and the coordinator
//! would do meanwhile is scheduled before, or is another task of that loop. A
//! request takes as long as its executor sleeps, and one that keeps the thread
//! moves the clock for everybody. So the tests take no time, and what they
//! count is exact. Only tests of what the machine does itself are on the real
//! clock: see the end of the file.

mod common;

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::rc::Rc;
use std::time::{Duration, Instant};

use netanvil_clock::blocking;
use netanvil_clock::sim::{self, Sim};
use netanvil_core::in_flight::InFlightLimit;
use netanvil_core::io_worker::{io_worker_loop, Counting, IoWorkerConfig, WorkerMetrics};
use netanvil_core::timer_thread::HANDOUT_LEAD;
use netanvil_core::{ScheduledRequest, WorkerControl};
use netanvil_http::{HeaderTransformer, NoopTransformer, SimpleGenerator};
use netanvil_metrics::HdrMetricsCollector;
use netanvil_types::target::Targets;
use netanvil_types::{
    ConnectionUse, Counts, EventRecorder, ExecutionResult, GenerateError, HttpRequestSpec,
    MetricsCollector, MetricsSnapshot, NoopEventRecorder, RequestContext, RequestExecutor,
    RequestGenerator, RequestTransformer, TimingBreakdown,
};

fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

fn us(micros: u64) -> Duration {
    Duration::from_micros(micros)
}

fn now() -> Instant {
    netanvil_clock::now()
}

/// What a worker takes to end after its last snapshot: `CLOSE_TURNS` times
/// `CLOSE_TURN` of the worker.
const CLOSING: Duration = Duration::from_millis(20);

/// As `MAX_BATCH` of the worker: how many requests it starts before it lets
/// them run.
const MAX_BATCH: u64 = 61;

// ---------------------------------------------------------------------------
// Mock executor: records call count, returns instant success
// ---------------------------------------------------------------------------

struct MockExecutor {
    call_count: Cell<u64>,
}

impl MockExecutor {
    fn new() -> Self {
        Self {
            call_count: Cell::new(0),
        }
    }
}

impl RequestExecutor for MockExecutor {
    type Spec = HttpRequestSpec;
    type PacketSource = netanvil_types::NoopPacketSource;

    async fn execute(&self, _spec: &HttpRequestSpec, context: &RequestContext) -> ExecutionResult {
        self.call_count.set(self.call_count.get() + 1);
        ExecutionResult {
            request_id: context.request_id,
            intended_time: context.intended_time,
            sent_time: context.sent_time,
            actual_time: context.actual_time,
            dispatch_time: context.dispatch_time,
            timing: TimingBreakdown {
                total: Duration::from_micros(100),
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
// Scripted executor: runs a closure, then succeeds
// ---------------------------------------------------------------------------

struct FnExecutor<F>(F);

const IN_USE: ConnectionUse = ConnectionUse {
    open: 2,
    waiting: 3,
    at_file_limit: false,
    has_streams: false,
};

impl<F, Fut> RequestExecutor for FnExecutor<F>
where
    F: Fn(HttpRequestSpec, u64) -> Fut,
    Fut: Future<Output = ()>,
{
    type Spec = HttpRequestSpec;
    type PacketSource = netanvil_types::NoopPacketSource;

    fn connection_use(&self) -> Option<ConnectionUse> {
        Some(IN_USE)
    }

    async fn execute(&self, spec: &HttpRequestSpec, context: &RequestContext) -> ExecutionResult {
        let start = now();
        (self.0)(spec.clone(), context.request_id).await;
        ExecutionResult {
            request_id: context.request_id,
            intended_time: context.intended_time,
            sent_time: context.sent_time,
            actual_time: context.actual_time,
            dispatch_time: context.dispatch_time,
            timing: TimingBreakdown {
                total: netanvil_clock::since(start),
                ..Default::default()
            },
            status: Some(200),
            bytes_sent: 0,
            bytes_received: 64,
            response_size: 64,
            error: None,
            response_headers: None,
            response_body: None,
        }
    }
}

/// A worker that executes its requests with `execute`, and where its snapshots
/// arrive.
fn worker<F, Fut>(
    adjust: impl FnOnce(&mut IoWorkerConfig),
    fire_rx: flume::Receiver<ScheduledRequest>,
    limit: Option<usize>,
    execute: F,
) -> (impl Future<Output = ()>, flume::Receiver<MetricsSnapshot>)
where
    F: Fn(HttpRequestSpec, u64) -> Fut + 'static,
    Fut: Future<Output = ()> + 'static,
{
    let (metrics_tx, metrics_rx) = flume::unbounded();
    let mut config = common::worker_config(fire_rx, metrics_tx, 0, Duration::from_secs(60));
    adjust(&mut config);
    let worker = io_worker_loop(
        config,
        SimpleGenerator::get(vec!["http://original.test/".into()]),
        Rc::new(HeaderTransformer::new(vec![(
            "X-Original".into(),
            "yes".into(),
        )])),
        Rc::new(FnExecutor(execute)),
        WorkerMetrics::without_warmup(HdrMetricsCollector::new(0, vec![], false)),
        Rc::new(NoopEventRecorder) as Rc<dyn EventRecorder>,
        Rc::new(InFlightLimit::new(limit)),
    );
    (worker, metrics_rx)
}

/// Run a worker in the event loop of this thread until it exits. Returns all
/// its snapshots.
async fn run_worker<F, Fut>(
    adjust: impl FnOnce(&mut IoWorkerConfig),
    fire_rx: flume::Receiver<ScheduledRequest>,
    limit: Option<usize>,
    execute: F,
) -> Vec<MetricsSnapshot>
where
    F: Fn(HttpRequestSpec, u64) -> Fut + 'static,
    Fut: Future<Output = ()> + 'static,
{
    let (worker, metrics_rx) = worker(adjust, fire_rx, limit, execute);
    worker.await;
    metrics_rx.drain().collect()
}

/// A request that is handed out now, this long before it is due.
fn due_in(lead: Duration) -> ScheduledRequest {
    let sent_time = now();
    ScheduledRequest {
        intended_time: sent_time + lead,
        sent_time,
    }
}

fn due_now() -> ScheduledRequest {
    due_in(Duration::ZERO)
}

/// A closed fire channel that still holds `n` requests.
fn queued(n: usize) -> flume::Receiver<ScheduledRequest> {
    let (tx, rx) = flume::unbounded();
    for _ in 0..n {
        tx.send(due_now()).unwrap();
    }
    rx
}

/// Totals of (completed, errors, in-flight drops, abandoned).
fn outcomes(snapshots: &[MetricsSnapshot]) -> (u64, u64, u64, u64) {
    snapshots.iter().fold((0, 0, 0, 0), |t, s| {
        (
            t.0 + s.counts.requests,
            t.1 + s.counts.errors,
            t.2 + s.counts.in_flight_drops,
            t.3 + s.abandoned_requests,
        )
    })
}

/// The completed requests of each snapshot.
fn requests(snapshots: &[MetricsSnapshot]) -> Vec<u64> {
    snapshots.iter().map(|s| s.counts.requests).collect()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn workers_take_turns_in_the_request_id_space() {
    let ids = |core_id| {
        sim::run(async move {
            let seen = Rc::new(RefCell::new(Vec::new()));
            let record = seen.clone();
            run_worker(
                move |config| {
                    config.core_id = core_id;
                    config.num_workers = 4;
                },
                queued(3),
                None,
                move |_, id| {
                    record.borrow_mut().push(id);
                    async {}
                },
            )
            .await;
            seen.take()
        })
    };
    // No per-core range that a long run could overflow into the next one.
    assert_eq!(ids(0), [0, 4, 8]);
    assert_eq!(ids(1), [1, 5, 9]);
    assert_eq!(ids(3), [3, 7, 11]);
}

#[test]
fn io_worker_fires_requests_from_channel() {
    // 50 requests, one per millisecond. They come in rounds of ten, so most of
    // them before they are due.
    sim::run(async {
        let (fire_tx, fire_rx) = flume::bounded::<ScheduledRequest>(128);
        for round in 0..5 {
            let fire_tx = fire_tx.clone();
            sim::after(ms(10 * round), move || {
                (0..10).for_each(|i| fire_tx.send(due_in(ms(i))).unwrap());
            });
        }
        sim::after(ms(145), move || drop(fire_tx));

        let started = Rc::new(RefCell::new(Vec::new()));
        let log = started.clone();
        let snapshots = run_worker(
            |config| config.metrics_interval = ms(50),
            fire_rx,
            None,
            move |_, _| {
                log.borrow_mut().push(sim::elapsed());
                async {}
            },
        )
        .await;

        // Every request is executed, when it is due.
        assert_eq!(*started.borrow(), (0..50).map(ms).collect::<Vec<_>>());
        // Reported after 50 ms, after 100 ms and at the end.
        assert_eq!(requests(&snapshots), [50, 0, 0]);
        assert_eq!(sim::elapsed(), ms(145) + CLOSING);
    });
}

#[test]
fn io_worker_stops_on_stop_message() {
    // Verify Stop message causes clean, prompt shutdown.
    sim::run(async {
        // The channels stay open: only the message says that there are no more.
        let (fire_tx, fire_rx) = flume::bounded::<ScheduledRequest>(128);
        let (control_tx, control_rx) = flume::unbounded();

        // Send a few fires then stop
        (0..5).for_each(|_| fire_tx.send(due_now()).unwrap());
        control_tx.send(WorkerControl::Stop { at: now() }).unwrap();

        let snapshots = run_worker(
            |config| config.control_rx = control_rx,
            fire_rx,
            None,
            |_, _| async {},
        )
        .await;

        // One report when the sending ends, one with what was still to do.
        assert_eq!(requests(&snapshots), [0, 5]);
        assert_eq!(sim::elapsed(), CLOSING);
    });
}

#[test]
fn io_worker_exits_on_channel_disconnect() {
    // Dropping the sender should cause the worker to exit cleanly.
    sim::run(async {
        // Send a few fires then drop the sender
        let snapshots = run_worker(|_| {}, queued(3), None, |_, _| async {}).await;

        assert_eq!(requests(&snapshots), [3]);
        assert_eq!(sim::elapsed(), CLOSING);
    });
}

/// The URL and the names of the headers.
type SentSpec = (String, Vec<String>);

/// Execute 20 requests, send `update`, execute 20 more. Returns the specs of
/// both groups.
fn specs_around_update(update: WorkerControl) -> (Vec<SentSpec>, Vec<SentSpec>) {
    sim::run(async {
        let (fire_tx, fire_rx) = flume::unbounded();
        let (control_tx, control_rx) = flume::unbounded();
        let batch = move || (0..20).for_each(|_| fire_tx.send(due_now()).unwrap());
        batch();
        // The worker ends after this, as nobody can send any more.
        sim::after(ms(10), move || {
            control_tx.send(update).unwrap();
            // The worker empties the control channel before it takes requests.
            batch();
        });

        let specs = Rc::new(RefCell::new(Vec::new()));
        let log = specs.clone();
        run_worker(
            |config| config.control_rx = control_rx,
            fire_rx,
            None,
            move |spec, _| {
                let names = spec.all_headers().map(|(name, _)| name.to_string());
                let names = names.collect();
                log.borrow_mut().push((spec.url, names));
                std::future::ready(())
            },
        )
        .await;

        let mut before = specs.take();
        let after = before.split_off(20);
        assert_eq!(after.len(), 20);
        (before, after)
    })
}

#[test]
fn io_worker_handles_target_update() {
    // Verify UpdateTargets propagates to the generator, changing which URLs are hit.
    let (before, after) = specs_around_update(WorkerControl::UpdateTargets(
        vec![
            "http://new-target.test/a".to_string(),
            "http://new-target.test/b".to_string(),
        ]
        .into(),
    ));
    assert!(before.iter().all(|(url, _)| url.contains("original.test")));
    let count = |suffix: &str| {
        after
            .iter()
            .filter(|(url, _)| url.ends_with(suffix))
            .count()
    };
    assert_eq!(
        (count("new-target.test/a"), count("new-target.test/b")),
        (10, 10),
        "should round-robin across both new targets"
    );
}

#[test]
fn io_worker_handles_header_update() {
    // Verify UpdateMetadata propagates to the transformer.
    let (before, after) = specs_around_update(WorkerControl::UpdateMetadata(vec![
        ("X-New-Header".into(), "new-value".into()),
        ("Authorization".into(), "Bearer token123".into()),
    ]));
    assert!(before.iter().all(|(_, names)| names == &["x-original"]));
    // The original header is replaced, not appended to.
    assert!(after
        .iter()
        .all(|(_, names)| names == &["x-new-header", "authorization"]));
}

#[test]
fn io_worker_sends_periodic_metrics_snapshots() {
    sim::run(async {
        let (fire_tx, fire_rx) = flume::bounded::<ScheduledRequest>(1024);
        let (metrics_tx, metrics_rx) = flume::unbounded::<MetricsSnapshot>();

        // 200 requests per second for two seconds, each handed out when it is due.
        for i in 0..400 {
            let fire_tx = fire_tx.clone();
            sim::after(ms(5 * i), move || fire_tx.send(due_now()).unwrap());
        }
        sim::after(ms(2000), move || drop(fire_tx));
        // When each snapshot comes, and with how many requests.
        let coordinator = compio::runtime::spawn(async move {
            let mut reports = Vec::new();
            while let Ok(snapshot) = metrics_rx.recv_async().await {
                reports.push((sim::elapsed(), snapshot.counts.requests));
            }
            reports
        });

        run_worker(
            |config| {
                config.metrics_tx = metrics_tx;
                config.metrics_interval = ms(200);
            },
            fire_rx,
            None,
            |_, _| std::future::ready(()),
        )
        .await;

        // After each interval one with what was due in it, and the final one.
        let mut expected: Vec<_> = (1..=10).map(|i| (ms(200 * i), 40)).collect();
        expected.push((ms(2000), 0));
        assert_eq!(coordinator.await.unwrap(), expected);
    });
}

#[test]
fn requests_in_flight_at_the_end_are_completed() {
    sim::run(async {
        let snapshots = run_worker(
            |_| {},
            queued(100),
            None,
            |_, _| netanvil_clock::sleep(ms(200)),
        )
        .await;
        assert_eq!(outcomes(&snapshots), (100, 0, 0, 0));
        // The worker ends with them.
        assert_eq!(sim::elapsed(), ms(200) + CLOSING);
    });
}

#[test]
fn requests_that_outlast_the_drain_timeout_are_reported_as_abandoned() {
    // Odd requests never finish. The limit forces some drops as well.
    sim::run(async {
        let snapshots = run_worker(
            |config| config.drain_timeout = ms(100),
            queued(100),
            Some(10),
            |_, id| async move {
                if id % 2 == 1 {
                    std::future::pending::<()>().await;
                }
            },
        )
        .await;
        // The worker takes 61 requests before any of them runs: ten get a place,
        // 51 do not. Five of the ten are done when it takes the other 39, so
        // five of those get a place, of which three get done.
        assert_eq!(outcomes(&snapshots), (5 + 3, 0, 51 + 34, 5 + 2));
        assert_eq!(sim::elapsed(), ms(100) + CLOSING);
    });
}

#[test]
fn abort_does_not_wait_for_anything() {
    sim::run(async {
        let (control_tx, control_rx) = flume::unbounded();
        let snapshots = run_worker(
            |config| {
                config.control_rx = control_rx;
                config.drain_timeout = Duration::from_secs(3600);
            },
            queued(3),
            None,
            move |_, id| {
                if id == 2 {
                    control_tx.send(WorkerControl::Abort).unwrap();
                }
                std::future::pending()
            },
        )
        .await;
        assert_eq!(outcomes(&snapshots), (0, 0, 0, 3));
        assert_eq!(sim::elapsed(), CLOSING);
    });
}

#[test]
fn a_panicking_request_is_an_error_and_does_not_affect_others() {
    sim::run(async {
        let snapshots = run_worker(
            |_| {},
            queued(10),
            Some(1000),
            |_, id| async move {
                assert_ne!(id % 5, 0, "deliberate panic");
            },
        )
        .await;
        assert_eq!(outcomes(&snapshots), (10, 2, 0, 0));
        assert_eq!(snapshots.last().unwrap().in_flight_count, 0);
    });
}

#[test]
fn reports_are_sent_without_any_requests() {
    sim::run(async {
        let (fire_tx, fire_rx) = flume::bounded(1);
        let (metrics_tx, metrics_rx) = flume::unbounded::<MetricsSnapshot>();
        let coordinator = compio::runtime::spawn(async move {
            let mut reported_at = Vec::new();
            for _ in 0..3 {
                metrics_rx.recv_async().await.unwrap();
                reported_at.push(sim::elapsed());
            }
            drop(fire_tx);
            reported_at
        });
        run_worker(
            |config| {
                config.metrics_tx = metrics_tx;
                config.metrics_interval = ms(20);
            },
            fire_rx,
            None,
            |_, _| std::future::ready(()),
        )
        .await;
        assert_eq!(coordinator.await.unwrap(), [20, 40, 60].map(ms));
    });
}

/// The numbers are totals, whether or not there was a snapshot in between.
#[test]
fn a_worker_tells_what_it_has_counted_between_its_snapshots() {
    for snapshot_interval in [Duration::from_secs(60), ms(15)] {
        sim::run(async move {
            let (fire_tx, fire_rx) = flume::unbounded();
            let (counts_tx, counts_rx) = flume::unbounded::<Counts>();
            // Five requests at the start, and five between the fifth and the
            // sixth time that the worker tells its counts.
            for at in [ms(0), ms(55)] {
                let fire_tx = fire_tx.clone();
                sim::after(at, move || {
                    (0..5).for_each(|_| fire_tx.send(due_now()).unwrap());
                });
            }
            sim::after(ms(105), move || drop(fire_tx));

            let snapshots = run_worker(
                |config| {
                    config.metrics_interval = snapshot_interval;
                    config.counting = Some(Counting {
                        tx: counts_tx,
                        interval: ms(10),
                    });
                },
                fire_rx,
                None,
                |_, _| std::future::ready(()),
            )
            .await;

            // Every 10 ms.
            let told: Vec<_> = counts_rx.drain().map(|counts| counts.requests).collect();
            assert_eq!(told, [5, 5, 5, 5, 5, 10, 10, 10, 10, 10]);
            let requests = snapshots.iter().map(|s| s.counts.requests).sum::<u64>();
            assert_eq!(requests, 10);
        });
    }
}

/// Counts come shortly before each check of the coordinator, also after a request
/// that has blocked the worker for a while.
#[test]
fn a_worker_that_was_stuck_tells_its_counts_in_the_same_cadence_again() {
    sim::run(async {
        let (fire_tx, fire_rx) = flume::unbounded();
        let (control_tx, control_rx) = flume::unbounded();
        let (counts_tx, counts_rx) = flume::unbounded::<Counts>();
        let start = now();
        control_tx
            .send(WorkerControl::Start {
                at: start,
                measure_from: start,
            })
            .unwrap();
        let coordinator = compio::runtime::spawn(async move {
            let mut told_at = Vec::new();
            counts_rx.recv_async().await.unwrap();
            told_at.push(sim::elapsed());
            fire_tx.send(due_now()).unwrap();
            // Late, because of the request, and then on time.
            for _ in 0..2 {
                counts_rx.recv_async().await.unwrap();
                told_at.push(sim::elapsed());
            }
            told_at
        });
        run_worker(
            |config| {
                config.control_rx = control_rx;
                config.counting = Some(Counting {
                    tx: counts_tx,
                    interval: ms(100),
                });
            },
            fire_rx,
            None,
            |_, _| async { blocking::sleep(ms(150)) },
        )
        .await;
        assert_eq!(coordinator.await.unwrap(), [90, 240, 290].map(ms));
    });
}

/// Otherwise nobody could see what was measured while it waits for answers.
#[test]
fn a_worker_reports_when_the_sending_ends() {
    sim::run(async {
        let (fire_tx, fire_rx) = flume::unbounded();
        let (control_tx, control_rx) = flume::unbounded();
        let (metrics_tx, metrics_rx) = flume::unbounded::<MetricsSnapshot>();
        // The second one is not answered.
        (0..2).for_each(|_| fire_tx.send(due_now()).unwrap());
        let coordinator = compio::runtime::spawn(async move {
            netanvil_clock::sleep(ms(50)).await;
            let stop = WorkerControl::Stop { at: now() };
            control_tx.send(stop).unwrap();
            let report = metrics_rx.recv_async().await;
            let reported_at = sim::elapsed();
            control_tx.send(WorkerControl::Abort).unwrap();
            (report, reported_at, metrics_rx.recv_async().await)
        });
        run_worker(
            |config| {
                config.control_rx = control_rx;
                config.metrics_tx = metrics_tx;
                config.drain_timeout = Duration::from_secs(3600);
            },
            fire_rx,
            None,
            |_, id| async move {
                if id == 1 {
                    std::future::pending::<()>().await;
                }
            },
        )
        .await;
        let (report, reported_at, end) = coordinator.await.unwrap();
        let report = report.expect("a report before the end");
        assert_eq!(reported_at, ms(50));
        assert_eq!((report.counts.requests, report.in_flight_count), (1, 1));
        assert_eq!(report.connections, Some(IN_USE));
        assert_eq!(end.unwrap().abandoned_requests, 1);
    });
}

#[test]
fn an_overloaded_worker_still_completes_requests_and_reports() {
    // The fire channel is never empty while the test runs, and every request
    // occupies the core for a while.
    let request_takes = us(100);
    sim::run(async move {
        let (fire_tx, fire_rx) = flume::bounded(1024);
        let (metrics_tx, metrics_rx) = flume::unbounded::<MetricsSnapshot>();
        let fill = move || while fire_tx.try_send(due_now()).is_ok() {};
        fill();
        sim::every(request_takes, fill);
        let (control_tx, control_rx) = flume::unbounded();
        let coordinator = compio::runtime::spawn(async move {
            let mut reports = Vec::new();
            for _ in 0..5 {
                reports.push(metrics_rx.recv_async().await.unwrap());
            }
            control_tx.send(WorkerControl::Abort).unwrap();
            reports.push(metrics_rx.recv_async().await.unwrap());
            reports
        });
        run_worker(
            |config| {
                config.metrics_tx = metrics_tx;
                config.control_rx = control_rx;
                config.metrics_interval = ms(50);
            },
            fire_rx,
            None,
            move |_, _| async move { blocking::sleep(request_takes) },
        )
        .await;

        let reports = coordinator.await.unwrap();
        // The worker looks at the clock between two batches, of which each takes
        // 6.1 ms. So the first report, which is due after 50 ms, comes after
        // nine of them. The others keep the cadence, and come after eight more
        // each. The abort is found after one more batch.
        let batches = [9, 8, 8, 8, 8, 1];
        assert_eq!(requests(&reports), batches.map(|n| n * MAX_BATCH));
        // Requests keep completing: no batch before the previous one is done.
        assert!(reports.iter().all(|report| report.in_flight_count == 0));
        // Work that cannot be done stays in the channel, which is full, except
        // for the next request: the worker holds it to know when it is due.
        assert_eq!(reports[5].abandoned_requests, 1024 + 1);
    });
}

#[test]
fn waiting_for_the_core_counts_as_client_delay() {
    // Both requests are due at once, but the first blocks the core for 50ms.
    let block = ms(50);
    sim::run(async move {
        let snapshots = run_worker(
            |_| {},
            queued(2),
            None,
            move |_, _| async move { blocking::sleep(block) },
        )
        .await;
        let snapshot = snapshots.last().unwrap();
        let block_ns = block.as_nanos() as u64;
        let (latency, service) = (
            &snapshot.latency_histogram,
            &snapshot.service_time_histogram,
        );
        assert_eq!((latency.len(), service.len()), (2, 2));
        // The second request waited 50ms and then took 50ms itself.
        assert_eq!(
            (latency.count_at(block_ns), latency.count_at(2 * block_ns)),
            (1, 1)
        );
        assert_eq!(service.count_at(block_ns), 2);
        assert_eq!(snapshot.total_delay_max_ns, block_ns);
        // It was started on time, and waited for its turn as a task.
        assert_eq!(snapshot.worker_delay_sum_ns, 0);
        assert_eq!(snapshot.task_delay_sum_ns, block_ns);
    });
}

#[test]
fn an_abort_counts_requests_still_in_the_channel() {
    sim::run(async {
        let (control_tx, control_rx) = flume::unbounded();
        control_tx.send(WorkerControl::Abort).unwrap();
        let snapshots = run_worker(
            |config| config.control_rx = control_rx,
            queued(100),
            None,
            |_, _| std::future::ready(()),
        )
        .await;
        assert_eq!(outcomes(&snapshots), (0, 0, 0, 100));
    });
}

/// Yields to the runtime `n` times, like a request with many I/O steps.
async fn many_steps(n: u32) {
    for _ in 0..n {
        let mut yielded = false;
        std::future::poll_fn(|cx| {
            if std::mem::replace(&mut yielded, true) {
                return std::task::Poll::Ready(());
            }
            cx.waker().wake_by_ref();
            std::task::Poll::Pending
        })
        .await;
    }
}

/// Counts the requests taken from the channel.
struct CountingTransformer(Rc<Cell<u64>>);

impl RequestTransformer for CountingTransformer {
    type Spec = HttpRequestSpec;

    fn transform(&self, spec: HttpRequestSpec, _context: &RequestContext) -> HttpRequestSpec {
        self.0.set(self.0.get() + 1);
        spec
    }
}

#[test]
fn requests_do_not_pile_up_waiting_for_their_first_turn() {
    // Each request needs many turns on the core, so running requests compete
    // with new ones. The worker must not take more from the channel until the
    // ones it took have started, or the backlog grows without bound.
    sim::run(async {
        // More than the worker gets to. No time passes here, so nobody could
        // hand out more meanwhile.
        let fire_rx = queued(10_000);
        let (control_tx, control_rx) = flume::unbounded();
        let (metrics_tx, _metrics_rx) = flume::unbounded();
        let mut config = common::worker_config(fire_rx, metrics_tx, 0, Duration::from_secs(60));
        config.control_rx = control_rx;
        config.drain_timeout = Duration::ZERO;

        let taken = Rc::new(Cell::new(0));
        let max_backlog = Rc::new(Cell::new(0));
        let executor = {
            let (taken, max_backlog) = (taken.clone(), max_backlog.clone());
            let started = Cell::new(0);
            FnExecutor(move |_, _| {
                max_backlog.set(max_backlog.get().max(taken.get() - started.get()));
                started.set(started.get() + 1);
                if started.get() == 5_000 {
                    control_tx.send(WorkerControl::Abort).unwrap();
                }
                many_steps(200)
            })
        };
        io_worker_loop(
            config,
            SimpleGenerator::get(vec!["http://original.test/".into()]),
            Rc::new(CountingTransformer(taken.clone())),
            Rc::new(executor),
            WorkerMetrics::without_warmup(HdrMetricsCollector::new(0, vec![], false)),
            Rc::new(NoopEventRecorder) as Rc<dyn EventRecorder>,
            Rc::new(InFlightLimit::new(None)),
        )
        .await;
        // One batch.
        assert_eq!(max_backlog.get(), MAX_BATCH);
        // The one in which the abort was sent was the last.
        assert_eq!(taken.get(), 5_000_u64.next_multiple_of(MAX_BATCH));
    });
}

/// Counts recycled snapshots, and optionally panics when recording. Its windows
/// begin and end by the clock of the test: the real collector asks the system.
struct SpyCollector {
    inner: HdrMetricsCollector,
    recycled: Rc<Cell<u32>>,
    panics: bool,
    window_start: Cell<Instant>,
}

impl MetricsCollector for SpyCollector {
    fn record(&self, result: &ExecutionResult) {
        assert!(!self.panics, "deliberate panic");
        self.inner.record(result);
    }
    fn record_generator_error(&self, error: &GenerateError) {
        self.inner.record_generator_error(error);
    }
    fn counts(&self) -> Counts {
        self.inner.counts()
    }
    fn snapshot(&self) -> MetricsSnapshot {
        let mut snapshot = self.inner.snapshot();
        snapshot.window_end = now();
        snapshot.window_start = self.window_start.replace(snapshot.window_end);
        snapshot
    }
    fn recycle(&self, spent: MetricsSnapshot) {
        self.recycled.set(self.recycled.get() + 1);
        self.inner.recycle(spent);
    }
}

async fn run_with_spy(config: IoWorkerConfig, panics: bool) -> u32 {
    let recycled = Rc::new(Cell::new(0));
    let spy = SpyCollector {
        inner: HdrMetricsCollector::new(0, vec![], false),
        recycled: recycled.clone(),
        panics,
        window_start: Cell::new(now()),
    };
    io_worker_loop(
        config,
        SimpleGenerator::get(vec!["http://original.test/".into()]),
        Rc::new(NoopTransformer),
        Rc::new(MockExecutor::new()),
        WorkerMetrics::without_warmup(spy),
        Rc::new(NoopEventRecorder) as Rc<dyn EventRecorder>,
        Rc::new(InFlightLimit::new(None)),
    )
    .await;
    recycled.get()
}

#[test]
fn a_panicking_metrics_collector_ends_the_worker() {
    // Neither the channel nor the clock would end it.
    let clock = Sim::start();
    let (fire_tx, fire_rx) = flume::unbounded();
    fire_tx.send(due_now()).unwrap();
    let (metrics_tx, _metrics_rx) = flume::unbounded();
    let config = common::worker_config(fire_rx, metrics_tx, 0, Duration::from_secs(3600));
    let run = std::panic::AssertUnwindSafe(|| clock.block_on(run_with_spy(config, true)));
    let payload = std::panic::catch_unwind(run).unwrap_err();
    let message = payload.downcast_ref::<&str>().copied();
    assert_eq!(message, Some("deliberate panic"));
    // At once, and not before it has closed what it had open.
    assert_eq!(clock.elapsed(), CLOSING);
}

#[test]
fn returned_snapshots_reach_the_collector() {
    sim::run(async {
        let (fire_tx, fire_rx) = flume::unbounded();
        let (metrics_tx, metrics_rx) = flume::unbounded::<MetricsSnapshot>();
        let (recycle_tx, recycle_rx) = flume::unbounded();
        // The first three reports come back, each before the next one.
        for report in 1..=3 {
            let (metrics_rx, recycle_tx) = (metrics_rx.clone(), recycle_tx.clone());
            sim::after(ms(10 * report + 5), move || {
                let mut spent = metrics_rx.try_recv().unwrap();
                spent.clear_histograms();
                recycle_tx.send(spent).unwrap();
            });
        }
        // One more report, so that the last one is picked up.
        sim::after(ms(45), move || drop(fire_tx));
        let mut config = common::worker_config(fire_rx, metrics_tx, 0, ms(10));
        config.recycle_rx = recycle_rx;
        assert_eq!(run_with_spy(config, false).await, 3);
    });
}

#[test]
fn the_first_window_does_not_include_the_setup_time() {
    sim::run(async {
        let (control_tx, control_rx) = flume::unbounded();
        let (fire_tx, fire_rx) = flume::bounded(1);
        let (metrics_tx, metrics_rx) = flume::unbounded();
        // The setup takes 200 ms, and the test 50 ms.
        let start = now() + ms(200);
        sim::after(ms(200), move || {
            control_tx
                .send(WorkerControl::Start {
                    at: start,
                    measure_from: start,
                })
                .unwrap();
            fire_tx.send(due_now()).unwrap();
            sim::after(ms(50), move || drop(fire_tx));
        });
        let mut config = common::worker_config(fire_rx, metrics_tx, 0, Duration::from_secs(60));
        config.control_rx = control_rx;
        run_with_spy(config, false).await;

        let snapshots: Vec<_> = metrics_rx.drain().collect();
        assert_eq!(requests(&snapshots), [1]);
        let window = (snapshots[0].window_start, snapshots[0].window_end);
        assert_eq!(window, (start, start + ms(50)));
        assert_eq!(snapshots[0].worker_ns, ms(50).as_nanos() as u64);
    });
}

/// A generator that needs a while keeps the queue full.
struct SlowGenerator(SimpleGenerator);

impl RequestGenerator for SlowGenerator {
    type Spec = HttpRequestSpec;

    fn generate(&mut self, ctx: &RequestContext) -> Result<HttpRequestSpec, GenerateError> {
        blocking::sleep(ms(100));
        self.0.generate(ctx)
    }
}

#[test]
fn queued_requests_are_abandoned_when_somebody_stops_the_test() {
    sim::run(async {
        let (fire_tx, fire_rx) = flume::bounded(1000);
        let (control_tx, control_rx) = flume::unbounded();
        let (metrics_tx, metrics_rx) = flume::unbounded();
        let start = now();
        let measure_from = start + ms(100);
        let fire = move |due| {
            let request = ScheduledRequest {
                intended_time: due,
                sent_time: due,
            };
            fire_tx.send(request).unwrap();
        };
        let warmup = control_tx.send(WorkerControl::Start {
            at: start,
            measure_from,
        });
        warmup.unwrap();
        (0..300).for_each(|_| fire(start));
        (0..200).for_each(|_| fire(measure_from));
        // While the generator makes the third request.
        let abandon_tx = control_tx.clone();
        sim::after(ms(250), move || {
            abandon_tx.send(WorkerControl::AbandonLate).unwrap();
        });
        sim::after(ms(500), move || {
            // The timer thread was not done yet.
            (0..7).for_each(|_| fire(measure_from));
            control_tx.send(WorkerControl::Stop { at: now() }).unwrap();
        });

        let mut config = common::worker_config(fire_rx, metrics_tx, 0, ms(100));
        config.control_rx = control_rx;
        config.drain_timeout = Duration::from_secs(60);
        let collector = || Rc::new(HdrMetricsCollector::new(0, vec![], false));
        let metrics = WorkerMetrics {
            measured: collector(),
            warmup: Some(collector()),
        };
        io_worker_loop(
            config,
            SlowGenerator(SimpleGenerator::get(vec!["http://mock.test/".into()])),
            Rc::new(NoopTransformer),
            Rc::new(MockExecutor::new()),
            metrics,
            Rc::new(NoopEventRecorder) as Rc<dyn EventRecorder>,
            Rc::new(InFlightLimit::new(None)),
        )
        .await;
        // It ends with the stop: nothing is left to wait for.
        assert_eq!(sim::elapsed(), ms(500) + CLOSING);

        let (mut finished, mut abandoned) = ([0, 0], [0, 0]);
        for report in metrics_rx.drain() {
            let phase = usize::from(!report.warmup);
            finished[phase] += report.counts.requests;
            abandoned[phase] += report.abandoned_requests;
        }
        // The worker hears that somebody wants the end after the third request,
        // 300 ms into the test. All others are late by then.
        assert_eq!(finished, [3, 0]);
        assert_eq!(abandoned, [297, 207]);
    });
}

/// On the first flush, a late request arrives together with the stop. The end of
/// the warmup makes the worker flush between the abandoning of late requests and
/// the next batch.
struct ArrivesLate(RefCell<Option<Box<dyn FnOnce()>>>);

impl EventRecorder for ArrivesLate {
    fn record(&self, _result: &ExecutionResult, _warmup: bool) {}
    fn flush(&self) {
        if let Some(arrive) = self.0.borrow_mut().take() {
            arrive();
        }
    }
}

#[test]
fn a_late_request_that_arrives_after_the_others_were_abandoned_is_not_started() {
    sim::run(async {
        let (fire_tx, fire_rx) = flume::unbounded();
        let (control_tx, control_rx) = flume::unbounded();
        let (metrics_tx, metrics_rx) = flume::unbounded();
        let start = now() - Duration::from_secs(1);
        let begin = WorkerControl::Start {
            at: start,
            measure_from: start,
        };
        control_tx.send(begin).unwrap();
        control_tx.send(WorkerControl::AbandonLate).unwrap();
        let arrive = move || {
            let due = now() - HANDOUT_LEAD * 2;
            let request = ScheduledRequest {
                intended_time: due,
                sent_time: due,
            };
            fire_tx.send(request).unwrap();
            let stop = WorkerControl::Stop { at: now() };
            control_tx.send(stop).unwrap();
        };

        let mut config = common::worker_config(fire_rx, metrics_tx, 0, Duration::from_secs(60));
        config.control_rx = control_rx;
        io_worker_loop(
            config,
            SimpleGenerator::get(vec!["http://mock.test/".into()]),
            Rc::new(NoopTransformer),
            Rc::new(MockExecutor::new()),
            WorkerMetrics {
                measured: Rc::new(HdrMetricsCollector::new(0, vec![], false)),
                warmup: Some(Rc::new(HdrMetricsCollector::new(0, vec![], false))),
            },
            Rc::new(ArrivesLate(RefCell::new(Some(Box::new(arrive))))) as Rc<dyn EventRecorder>,
            Rc::new(InFlightLimit::new(None)),
        )
        .await;
        let snapshots: Vec<_> = metrics_rx.drain().collect();
        assert_eq!(outcomes(&snapshots), (0, 0, 0, 1));
    });
}

/// During each of its calls, which take a while, the timer thread ends the test.
struct StoppedMeanwhile {
    call_takes: Duration,
    control_tx: flume::Sender<WorkerControl>,
    calls: Rc<Cell<u32>>,
}

impl RequestGenerator for StoppedMeanwhile {
    type Spec = HttpRequestSpec;

    fn generate(&mut self, ctx: &RequestContext) -> Result<HttpRequestSpec, GenerateError> {
        self.calls.set(self.calls.get() + 1);
        let stop = WorkerControl::Stop { at: now() };
        self.control_tx.send(stop).unwrap();
        blocking::sleep(self.call_takes);
        SimpleGenerator::get(vec!["http://mock.test/".into()]).generate(ctx)
    }
}

/// Run a worker with such a generator. Returns the number of calls, the numbers
/// of requests that were completed and abandoned, and how long the worker ran.
fn stopped_during_a_call(
    call_takes: Duration,
    drain_timeout: Duration,
    requests: usize,
    request_takes: Duration,
) -> (u32, u64, u64, Duration) {
    sim::run(async move {
        let (control_tx, control_rx) = flume::unbounded();
        let (metrics_tx, metrics_rx) = flume::unbounded();
        // The channel stays open: only the message says that there are no more.
        let (fire_tx, fire_rx) = flume::unbounded();
        for _ in 0..requests {
            fire_tx.send(due_now()).unwrap();
        }
        let mut config = common::worker_config(fire_rx, metrics_tx, 0, Duration::from_secs(60));
        config.control_rx = control_rx;
        config.drain_timeout = drain_timeout;
        let calls = Rc::new(Cell::new(0));
        let generator = StoppedMeanwhile {
            call_takes,
            control_tx,
            calls: calls.clone(),
        };
        io_worker_loop(
            config,
            generator,
            Rc::new(NoopTransformer),
            Rc::new(FnExecutor(move |_, _| netanvil_clock::sleep(request_takes))),
            WorkerMetrics::without_warmup(HdrMetricsCollector::new(0, vec![], false)),
            Rc::new(NoopEventRecorder) as Rc<dyn EventRecorder>,
            Rc::new(InFlightLimit::new(None)),
        )
        .await;
        let snapshots: Vec<_> = metrics_rx.drain().collect();
        let (completed, _, _, abandoned) = outcomes(&snapshots);
        (calls.get(), completed, abandoned, sim::elapsed() - CLOSING)
    })
}

/// Another call could take as long as the first one.
#[test]
fn a_worker_that_learns_late_of_the_end_starts_nothing_more() {
    let outcome = stopped_during_a_call(ms(50), ms(0), 5, ms(0));
    // The request that it was making is sent, and done at once.
    assert_eq!(outcome, (1, 1, 4, ms(50)));
}

/// The time for that begins when the worker can use it.
#[test]
fn a_worker_that_learns_late_of_the_end_still_waits_for_its_requests() {
    let outcome = stopped_during_a_call(ms(1000), ms(900), 1, ms(10));
    assert_eq!(outcome, (1, 1, 0, ms(1010)));
}

/// What was handed out early counts, also if the test is stopped then.
#[test]
fn a_stop_does_not_abandon_requests_that_are_on_time() {
    sim::run(async {
        let due_in_ms: Vec<u64> = (1..=20).map(|i| i * 10).collect();
        let (fire_rx, _) = queued_early(&due_in_ms);
        let (control_tx, control_rx) = flume::unbounded();
        control_tx.send(WorkerControl::AbandonLate).unwrap();
        control_tx.send(WorkerControl::Stop { at: now() }).unwrap();
        let snapshots = run_worker(
            |config| config.control_rx = control_rx,
            fire_rx,
            None,
            |_, _| std::future::ready(()),
        )
        .await;
        assert_eq!(outcomes(&snapshots), (20, 0, 0, 0));
        // The worker ends with the last one.
        assert_eq!(sim::elapsed(), ms(200) + CLOSING);
    });
}

/// The whole test has passed by the time the worker gets its first turn.
#[test]
fn a_worker_that_comes_late_loses_nothing() {
    sim::run(async {
        let start = now() - ms(1000);
        let (control_tx, control_rx) = flume::unbounded();
        let (fire_tx, fire_rx) = flume::unbounded();
        let (metrics_tx, metrics_rx) = flume::unbounded();
        let measure_from = start + ms(300);
        let begin = WorkerControl::Start {
            at: start,
            measure_from,
        };
        control_tx.send(begin).unwrap();
        for i in 0..100 {
            let due = start + ms(10 * i);
            let request = ScheduledRequest {
                intended_time: due,
                sent_time: due,
            };
            fire_tx.send(request).unwrap();
        }
        control_tx.send(WorkerControl::Stop { at: now() }).unwrap();

        let mut config = common::worker_config(fire_rx, metrics_tx, 0, ms(200));
        config.control_rx = control_rx;
        let collector = || Rc::new(HdrMetricsCollector::new(0, vec![], false));
        let logged = Rc::new(RefCell::new(Vec::new()));
        io_worker_loop(
            config,
            SimpleGenerator::get(vec!["http://original.test/".into()]),
            Rc::new(NoopTransformer),
            Rc::new(FnExecutor(|_, _| std::future::ready(()))),
            WorkerMetrics {
                measured: collector(),
                warmup: Some(collector()),
            },
            Rc::new(PhaseRecorder(logged.clone())),
            Rc::new(InFlightLimit::new(None)),
        )
        .await;
        let (warmup, measured): (Vec<_>, Vec<_>) = metrics_rx.drain().partition(|s| s.warmup);
        assert_eq!(outcomes(&warmup), (30, 0, 0, 0));
        assert_eq!(outcomes(&measured), (70, 0, 0, 0));
        // The recorder is told the same about each request, also about the one
        // that is due just when the warmup ends.
        let logged = logged.borrow();
        assert_eq!(logged.len(), 100);
        for (intended, warmup) in logged.iter() {
            assert_eq!(*warmup, *intended < measure_from, "{:?}", *intended - start);
        }
    });
}

/// Keeps when each request was due, and whether it is part of the warmup.
struct PhaseRecorder(Rc<RefCell<Vec<(Instant, bool)>>>);

impl EventRecorder for PhaseRecorder {
    fn record(&self, result: &ExecutionResult, warmup: bool) {
        self.0.borrow_mut().push((result.intended_time, warmup));
    }
    fn flush(&self) {}
}

/// Sends an update of the targets whenever a request was made.
struct UpdatingTransformer(flume::Sender<WorkerControl>);

impl RequestTransformer for UpdatingTransformer {
    type Spec = HttpRequestSpec;

    fn transform(&self, spec: HttpRequestSpec, _context: &RequestContext) -> HttpRequestSpec {
        let update = WorkerControl::UpdateTargets(Targets::default());
        self.0.send(update).unwrap();
        spec
    }
}

/// Logs calls: 'x' for a request, 'u' for an update of the targets.
struct LoggingExecutor {
    inner: MockExecutor,
    log: Rc<RefCell<String>>,
    /// Keeps the worker running until the first update.
    fire_tx: RefCell<Option<flume::Sender<ScheduledRequest>>>,
}

impl RequestExecutor for LoggingExecutor {
    type Spec = HttpRequestSpec;
    type PacketSource = netanvil_types::NoopPacketSource;

    async fn execute(&self, spec: &HttpRequestSpec, context: &RequestContext) -> ExecutionResult {
        self.log.borrow_mut().push('x');
        self.inner.execute(spec, context).await
    }

    fn update_targets(&self, _targets: &Targets) {
        self.log.borrow_mut().push('u');
        self.fire_tx.take();
    }
}

#[test]
fn executor_learns_of_new_targets_after_the_requests_to_old_ones() {
    sim::run(async {
        let (metrics_tx, _metrics_rx) = flume::unbounded();
        let (control_tx, control_rx) = flume::unbounded();
        let (fire_tx, fire_rx) = flume::unbounded();
        for _ in 0..3 {
            fire_tx.send(due_now()).unwrap();
        }
        let mut config = common::worker_config(fire_rx, metrics_tx, 0, Duration::from_secs(60));
        config.control_rx = control_rx;
        let log = Rc::new(RefCell::new(String::new()));
        io_worker_loop(
            config,
            SimpleGenerator::get(vec!["http://original.test/".into()]),
            Rc::new(UpdatingTransformer(control_tx)),
            Rc::new(LoggingExecutor {
                inner: MockExecutor::new(),
                log: log.clone(),
                fire_tx: Some(fire_tx).into(),
            }),
            WorkerMetrics::without_warmup(HdrMetricsCollector::new(0, vec![], false)),
            Rc::new(NoopEventRecorder) as Rc<dyn EventRecorder>,
            Rc::new(InFlightLimit::new(None)),
        )
        .await;
        // All three updates are there when the requests have run. The executor
        // hears of the latest.
        assert_eq!(*log.borrow(), "xxxu");
        // Nothing else happens until the next report, which is due in a minute.
        assert_eq!(sim::elapsed(), CLOSING);
    });
}

/// A closed fire channel with requests that are due this many milliseconds from
/// now, although they are there already.
fn queued_early(due_in_ms: &[u64]) -> (flume::Receiver<ScheduledRequest>, Vec<Instant>) {
    let (tx, rx) = flume::unbounded();
    let now = now();
    let due = |ms: &u64| now + Duration::from_millis(*ms);
    let due: Vec<_> = due_in_ms.iter().map(due).collect();
    for &intended_time in &due {
        tx.send(ScheduledRequest {
            intended_time,
            sent_time: now,
        })
        .unwrap();
    }
    (rx, due)
}

#[test]
fn requests_start_when_they_are_due_and_never_before() {
    sim::run(async {
        let (fire_rx, due) = queued_early(&[3, 3, 4, 30, 31]);
        let starts = Rc::new(RefCell::new(Vec::new()));
        let log = starts.clone();
        let snapshots = run_worker(
            |_| {},
            fire_rx,
            None,
            move |_, _| {
                log.borrow_mut().push(now());
                async {}
            },
        )
        .await;
        assert_eq!(outcomes(&snapshots), (5, 0, 0, 0));
        assert_eq!(*starts.borrow(), due);
        // The time of a test goes by when requests were sent, not handed out.
        let last_start = snapshots.iter().filter_map(|s| s.last_start).max();
        assert_eq!(last_start, Some(due[4]));
        // The wait is no delay of anybody.
        let sum = |f: fn(&MetricsSnapshot) -> u64| snapshots.iter().map(f).sum::<u64>();
        assert_eq!(sum(|s| s.timer_delay_sum_ns), 0);
        assert_eq!(sum(|s| s.worker_delay_sum_ns), 0);
        assert_eq!(sum(|s| s.task_delay_sum_ns), 0);
        assert_eq!(sum(|s| s.total_delay_sum_ns), 0);
        let early = ms(3 + 3 + 4 + 30 + 31);
        assert_eq!(sum(|s| s.handout_lead_sum_ns), early.as_nanos() as u64);
    });
}

#[test]
fn completions_are_handled_while_the_next_request_waits_for_its_time() {
    sim::run(async {
        let (fire_rx, _) = queued_early(&[0, 1000]);
        let ends = Rc::new(RefCell::new(Vec::new()));
        let log = ends.clone();
        run_worker(
            |_| {},
            fire_rx,
            None,
            move |_, _| {
                let log = log.clone();
                async move {
                    netanvil_clock::sleep(ms(20)).await;
                    log.borrow_mut().push(sim::elapsed());
                }
            },
        )
        .await;
        assert_eq!(*ends.borrow(), [ms(20), ms(1020)]);
    });
}

#[test]
fn a_worker_does_not_give_up_requests_before_they_are_due() {
    sim::run(async {
        let (fire_tx, fire_rx) = flume::unbounded();
        let (control_tx, control_rx) = flume::unbounded();
        let start = now();
        // As early as can be: the timer thread hands out what is due in less
        // than `HANDOUT_LEAD`.
        let lead = HANDOUT_LEAD - Duration::from_nanos(1);
        // The worker is waiting by then.
        sim::after(ms(100), move || {
            fire_tx.send(due_in(lead)).unwrap();
            control_tx.send(WorkerControl::Stop { at: now() }).unwrap();
        });
        let snapshots = run_worker(
            |config| {
                config.drain_timeout = Duration::ZERO;
                config.control_rx = control_rx;
            },
            fire_rx,
            None,
            |_, _| async {},
        )
        .await;
        assert_eq!(outcomes(&snapshots), (1, 0, 0, 0));
        // It was sent when it was due, and nothing kept the worker after that.
        let due = ms(100) + lead;
        let last_start = snapshots.iter().filter_map(|s| s.last_start).max();
        assert_eq!(last_start, Some(start + due));
        assert_eq!(sim::elapsed(), due + CLOSING);
    });
}

#[test]
fn an_abort_counts_requests_that_are_not_due_yet() {
    sim::run(async {
        let (fire_rx, _) = queued_early(&[0, 60_000, 60_001]);
        let (control_tx, control_rx) = flume::unbounded();
        let snapshots = run_worker(
            |config| config.control_rx = control_rx,
            fire_rx,
            None,
            move |_, _| {
                control_tx.send(WorkerControl::Abort).unwrap();
                async {}
            },
        )
        .await;
        assert_eq!(outcomes(&snapshots), (1, 0, 0, 2));
        assert_eq!(sim::elapsed(), CLOSING);
    });
}

// --- On the real clock: what the machine does. ---

/// Run a worker on this thread and the real clock until it exits. Returns all
/// its snapshots.
#[cfg(target_os = "linux")]
fn run_real_worker<F, Fut>(
    adjust: impl FnOnce(&mut IoWorkerConfig),
    fire_rx: flume::Receiver<ScheduledRequest>,
    limit: Option<usize>,
    execute: F,
) -> Vec<MetricsSnapshot>
where
    F: Fn(HttpRequestSpec, u64) -> Fut + 'static,
    Fut: Future<Output = ()> + 'static,
{
    let (worker, metrics_rx) = worker(adjust, fire_rx, limit, execute);
    let rt = compio::runtime::RuntimeBuilder::new().build().unwrap();
    rt.block_on(worker);
    metrics_rx.drain().collect()
}

/// When another task made a step, and how long this thread had been ready to run
/// without a CPU by then.
#[cfg(target_os = "linux")]
type Step = (Instant, u64);

/// Run a worker that polls before each due time. Returns those, the steps of
/// another task, and for how long the worker polled. That task only makes steps
/// while the worker gives way.
#[cfg(target_os = "linux")]
fn steps_while_polling(due_in_ms: &[u64]) -> (Vec<Instant>, Vec<Step>, Duration) {
    use compio::driver::op::{Interest, PollOnce};
    use std::os::unix::fs::FileExt;

    let mut all = vec![0];
    all.extend(due_in_ms);
    let (fire_rx, due) = queued_early(&all);
    // The last step is after the last due time.
    let end = *due.last().unwrap() + Duration::from_micros(200);
    let steps = Rc::new(RefCell::new(Vec::new()));
    let log = steps.clone();
    // Always writable, so that each step takes one turn of the runtime and no more.
    let socket = Rc::new(std::os::unix::net::UnixDatagram::unbound().unwrap());
    let schedstat = Rc::new(std::fs::File::open("/proc/thread-self/schedstat").unwrap());
    let snapshots = run_real_worker(
        |config| config.spin = true,
        fire_rx,
        None,
        move |_, id| {
            let (log, socket, schedstat) = (log.clone(), socket.clone(), schedstat.clone());
            async move {
                while id == 0 && Instant::now() < end {
                    let step = PollOnce::new(socket.clone(), Interest::Writable);
                    compio::runtime::submit(step).await.0.unwrap();
                    let mut text = [0; 96];
                    let length = schedstat.read_at(&mut text, 0).unwrap();
                    let text = std::str::from_utf8(&text[..length]).unwrap();
                    let waited = text.split_whitespace().nth(1).unwrap().parse().unwrap();
                    log.borrow_mut().push((Instant::now(), waited));
                }
            }
        },
    );
    let polled = snapshots.iter().map(|s| s.spin_ns).sum();
    let steps = steps.take();
    (due[1..].to_vec(), steps, Duration::from_nanos(polled))
}

/// A worker polls before a request is due, for as long as is left after it woke up.
/// That must not keep responses waiting, except for the last 5 us, in which it
/// cannot do anything else. If it did, the other task could not make a step then.
///
/// A due time only counts if the thread had a CPU all the time around it, which is
/// often enough on a busy machine, too. The usual time between two steps shows how
/// fast the machine is.
///
/// Not on a simulated clock: that one jumps to the due time, and a worker does not
/// poll before it.
#[test]
#[cfg(target_os = "linux")]
fn completions_are_handled_while_the_worker_polls_for_a_due_time() {
    // So soon that no shortage of CPUs can have stopped it from polling.
    let due_in_ms = [2, 3, 4, 5, 6, 7, 8];
    let started = Instant::now();
    let (mut waits, mut usual) = (Vec::new(), Vec::new());
    while waits.len() < 50 {
        let (due, steps, polled) = steps_while_polling(&due_in_ms);
        let waited = started.elapsed();
        assert!(
            waited < Duration::from_secs(40),
            "this machine is too busy to tell: {waits:?}"
        );
        // Woken up too late to poll.
        if polled < us(10) * due.len() as u32 {
            continue;
        }
        for due in due {
            let from = steps.partition_point(|(at, _)| *at < due - us(100));
            let to = steps.partition_point(|(at, _)| *at < due);
            if from == 0 || to == steps.len() || steps[from - 1].1 != steps[to].1 {
                continue;
            }
            waits.push(due - steps[to - 1].0);
            let before = steps[from - 1..to].windows(2);
            usual.extend(before.map(|pair| pair[1].0 - pair[0].0));
        }
    }
    waits.sort();
    usual.sort();
    let (typical, usual) = (waits[waits.len() / 2], usual[usual.len() / 2]);
    assert!(
        typical < us(5) + 2 * usual,
        "others waited for {typical:?}, but usually {usual:?}: {waits:?}"
    );
}
