//! Behavioral tests for the I/O worker loop.
//!
//! These tests validate the I/O worker in isolation by manually driving
//! the fire channel (no timer thread). They are the timer-thread-architecture
//! equivalents of the old worker_behavior.rs tests.

mod common;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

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
    Fut: std::future::Future<Output = ()>,
{
    type Spec = HttpRequestSpec;
    type PacketSource = netanvil_types::NoopPacketSource;

    fn connection_use(&self) -> Option<ConnectionUse> {
        Some(IN_USE)
    }

    async fn execute(&self, spec: &HttpRequestSpec, context: &RequestContext) -> ExecutionResult {
        let start = Instant::now();
        (self.0)(spec.clone(), context.request_id).await;
        ExecutionResult {
            request_id: context.request_id,
            intended_time: context.intended_time,
            sent_time: context.sent_time,
            actual_time: context.actual_time,
            dispatch_time: context.dispatch_time,
            timing: TimingBreakdown {
                total: start.elapsed(),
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

/// Run a worker on this thread until it exits. Returns all its snapshots.
fn run_worker<F, Fut>(
    adjust: impl FnOnce(&mut IoWorkerConfig),
    fire_rx: flume::Receiver<ScheduledRequest>,
    limit: Option<usize>,
    execute: F,
) -> Vec<MetricsSnapshot>
where
    F: Fn(HttpRequestSpec, u64) -> Fut + 'static,
    Fut: std::future::Future<Output = ()> + 'static,
{
    let (metrics_tx, metrics_rx) = flume::unbounded();
    let mut config = common::worker_config(fire_rx, metrics_tx, 0, Duration::from_secs(60));
    adjust(&mut config);
    let rt = compio::runtime::RuntimeBuilder::new().build().unwrap();
    rt.block_on(io_worker_loop(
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
    ));
    metrics_rx.drain().collect()
}

fn due_now() -> ScheduledRequest {
    let now = Instant::now();
    ScheduledRequest {
        intended_time: now,
        sent_time: now,
    }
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

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn workers_take_turns_in_the_request_id_space() {
    let ids = |core_id| {
        let seen = Rc::new(std::cell::RefCell::new(Vec::new()));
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
        );
        let mut ids = seen.borrow().clone();
        ids.sort_unstable();
        ids
    };
    // No per-core range that a long run could overflow into the next one.
    assert_eq!(ids(0), [0, 4, 8]);
    assert_eq!(ids(1), [1, 5, 9]);
    assert_eq!(ids(3), [3, 7, 11]);
}

#[test]
fn io_worker_fires_requests_from_channel() {
    // Send N Fire messages from another thread, verify N requests are executed.
    let (fire_tx, fire_rx) = flume::bounded::<ScheduledRequest>(128);
    let (metrics_tx, metrics_rx) = flume::unbounded();

    let n = 50u64;

    // Send fire events from another thread (like the real timer thread does),
    // giving the I/O worker time to process them.
    std::thread::spawn(move || {
        let now = Instant::now();
        for i in 0..n {
            fire_tx
                .send(ScheduledRequest {
                    intended_time: now + Duration::from_millis(i),
                    sent_time: now + Duration::from_millis(i),
                })
                .unwrap();
            // Small sleep to let the worker process between messages
            if i % 10 == 9 {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        // Give the worker time to process the last batch before stopping
        std::thread::sleep(Duration::from_millis(100));
        drop(fire_tx);
    });

    let rt = compio::runtime::RuntimeBuilder::new().build().unwrap();
    rt.block_on(async {
        let generator = SimpleGenerator::get(vec!["http://mock.test/".into()]);
        let executor = MockExecutor::new();
        let collector = HdrMetricsCollector::new(0, vec![], false);

        io_worker_loop(
            common::worker_config(fire_rx, metrics_tx, 0, Duration::from_millis(50)),
            generator,
            Rc::new(NoopTransformer),
            Rc::new(executor),
            WorkerMetrics::without_warmup(collector),
            Rc::new(NoopEventRecorder) as Rc<dyn EventRecorder>,
            Rc::new(InFlightLimit::new(None)),
        )
        .await;
    });

    // Collect all metrics
    let mut total = 0u64;
    while let Ok(snap) = metrics_rx.try_recv() {
        total += snap.counts.requests;
    }

    assert_eq!(total, n, "every request must be executed");
}

#[test]
fn io_worker_stops_on_stop_message() {
    // Verify Stop message causes clean, prompt shutdown.
    let (fire_tx, fire_rx) = flume::bounded::<ScheduledRequest>(128);
    let (metrics_tx, _metrics_rx) = flume::unbounded();

    // Send a few fires then stop
    let now = Instant::now();
    for _ in 0..5 {
        fire_tx
            .send(ScheduledRequest {
                intended_time: now,
                sent_time: now,
            })
            .unwrap();
    }
    drop(fire_tx);

    let rt = compio::runtime::RuntimeBuilder::new().build().unwrap();
    let before = Instant::now();
    rt.block_on(async {
        let generator = SimpleGenerator::get(vec!["http://mock.test/".into()]);
        let executor = MockExecutor::new();
        let collector = HdrMetricsCollector::new(0, vec![], false);

        io_worker_loop(
            common::worker_config(fire_rx, metrics_tx, 0, Duration::from_millis(100)),
            generator,
            Rc::new(NoopTransformer),
            Rc::new(executor),
            WorkerMetrics::without_warmup(collector),
            Rc::new(NoopEventRecorder) as Rc<dyn EventRecorder>,
            Rc::new(InFlightLimit::new(None)),
        )
        .await;
    });
    let elapsed = before.elapsed();

    assert!(
        elapsed < Duration::from_secs(2),
        "worker should stop promptly on Stop message, took {:?}",
        elapsed
    );
}

#[test]
fn io_worker_exits_on_channel_disconnect() {
    // Dropping the sender should cause the worker to exit cleanly.
    let (fire_tx, fire_rx) = flume::bounded::<ScheduledRequest>(128);
    let (metrics_tx, _metrics_rx) = flume::unbounded();

    // Send a few fires then drop the sender
    let now = Instant::now();
    for _ in 0..3 {
        fire_tx
            .send(ScheduledRequest {
                intended_time: now,
                sent_time: now,
            })
            .unwrap();
    }
    drop(fire_tx);

    let rt = compio::runtime::RuntimeBuilder::new().build().unwrap();
    let before = Instant::now();
    rt.block_on(async {
        let generator = SimpleGenerator::get(vec!["http://mock.test/".into()]);
        let executor = MockExecutor::new();
        let collector = HdrMetricsCollector::new(0, vec![], false);

        io_worker_loop(
            common::worker_config(fire_rx, metrics_tx, 0, Duration::from_millis(100)),
            generator,
            Rc::new(NoopTransformer),
            Rc::new(executor),
            WorkerMetrics::without_warmup(collector),
            Rc::new(NoopEventRecorder) as Rc<dyn EventRecorder>,
            Rc::new(InFlightLimit::new(None)),
        )
        .await;
    });
    let elapsed = before.elapsed();

    assert!(
        elapsed < Duration::from_secs(2),
        "worker should exit on channel disconnect, took {:?}",
        elapsed
    );
}

/// The URL and the names of the headers.
type SentSpec = (String, Vec<String>);

/// Execute 20 requests, send `update`, execute 20 more. Returns the specs of
/// both groups.
fn specs_around_update(update: WorkerControl) -> (Vec<SentSpec>, Vec<SentSpec>) {
    let (fire_tx, fire_rx) = flume::unbounded();
    let (control_tx, control_rx) = flume::unbounded();
    let (spec_tx, spec_rx) = flume::unbounded::<SentSpec>();

    let driver = std::thread::spawn(move || {
        let batch = || -> Vec<_> {
            for _ in 0..20 {
                fire_tx.send(due_now()).unwrap();
            }
            spec_rx.iter().take(20).collect()
        };
        let before = batch();
        control_tx.send(update).unwrap();
        // The worker empties the control channel before it takes requests.
        let after = batch();
        (before, after)
    });
    run_worker(
        |config| config.control_rx = control_rx,
        fire_rx,
        None,
        move |spec, _| {
            let names = spec.all_headers().map(|(name, _)| name.to_string());
            let names = names.collect();
            spec_tx.send((spec.url, names)).unwrap();
            std::future::ready(())
        },
    );
    driver.join().unwrap()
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
    // Drive the worker for a while and verify metrics snapshots arrive periodically.
    let (fire_tx, fire_rx) = flume::bounded::<ScheduledRequest>(1024);
    let (metrics_tx, metrics_rx) = flume::unbounded();

    // We'll send fire events from another thread at a steady pace
    std::thread::spawn(move || {
        let start = Instant::now();
        let duration = Duration::from_secs(2);
        let interval = Duration::from_millis(5); // 200 RPS

        let mut next = start;
        while start.elapsed() < duration {
            if Instant::now() >= next {
                let _ = fire_tx.send(ScheduledRequest {
                    intended_time: next,
                    sent_time: next,
                });
                next += interval;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        drop(fire_tx);
    });

    let rt = compio::runtime::RuntimeBuilder::new().build().unwrap();
    rt.block_on(async {
        let generator = SimpleGenerator::get(vec!["http://mock.test/".into()]);
        let executor = MockExecutor::new();
        let collector = HdrMetricsCollector::new(0, vec![], false);

        io_worker_loop(
            common::worker_config(fire_rx, metrics_tx, 0, Duration::from_millis(200)),
            generator,
            Rc::new(NoopTransformer),
            Rc::new(executor),
            WorkerMetrics::without_warmup(collector),
            Rc::new(NoopEventRecorder) as Rc<dyn EventRecorder>,
            Rc::new(InFlightLimit::new(None)),
        )
        .await;
    });

    // 2 seconds / 200ms interval ≈ 10 snapshots, plus the final one
    let mut snapshot_count = 0;
    let mut total_requests = 0u64;
    while let Ok(snap) = metrics_rx.try_recv() {
        snapshot_count += 1;
        total_requests += snap.counts.requests;
    }

    assert!(
        snapshot_count >= 5,
        "expected at least 5 snapshots over 2 seconds with 200ms interval, got {snapshot_count}"
    );
    assert!(
        total_requests > 200,
        "total requests across snapshots should be ~400, got {total_requests}"
    );
}

#[test]
fn requests_in_flight_at_the_end_are_completed() {
    let snapshots = run_worker(
        |_| {},
        queued(100),
        None,
        |_, _| compio::time::sleep(Duration::from_millis(200)),
    );
    assert_eq!(outcomes(&snapshots), (100, 0, 0, 0));
}

#[test]
fn requests_that_outlast_the_drain_timeout_are_reported_as_abandoned() {
    // Odd requests never finish. The limit forces some drops as well.
    let snapshots = run_worker(
        |config| config.drain_timeout = Duration::from_millis(100),
        queued(100),
        Some(10),
        |_, id| async move {
            if id % 2 == 1 {
                std::future::pending::<()>().await;
            }
        },
    );
    let (completed, errors, drops, abandoned) = outcomes(&snapshots);
    assert_eq!(errors, 0);
    assert!(abandoned > 0);
    assert!(drops > 0);
    assert_eq!(completed + drops + abandoned, 100);
}

#[test]
fn abort_does_not_wait_for_anything() {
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
    );
    assert_eq!(outcomes(&snapshots), (0, 0, 0, 3));
}

#[test]
fn a_panicking_request_is_an_error_and_does_not_affect_others() {
    let snapshots = run_worker(
        |_| {},
        queued(10),
        Some(1000),
        |_, id| async move {
            assert_ne!(id % 5, 0, "deliberate panic");
        },
    );
    assert_eq!(outcomes(&snapshots), (10, 2, 0, 0));
    assert_eq!(snapshots.last().unwrap().in_flight_count, 0);
}

#[test]
fn reports_are_sent_without_any_requests() {
    let (fire_tx, fire_rx) = flume::bounded(1);
    let (metrics_tx, metrics_rx) = flume::unbounded();
    let driver = std::thread::spawn(move || {
        let reports = (0..3)
            .filter(|_| metrics_rx.recv_timeout(Duration::from_secs(5)).is_ok())
            .count();
        drop(fire_tx);
        reports
    });
    run_worker(
        |config| {
            config.metrics_tx = metrics_tx;
            config.metrics_interval = Duration::from_millis(20);
        },
        fire_rx,
        None,
        |_, _| std::future::ready(()),
    );
    assert_eq!(driver.join().unwrap(), 3);
}

/// The numbers are totals, whether or not there was a snapshot in between.
#[test]
fn a_worker_tells_what_it_has_counted_between_its_snapshots() {
    for snapshot_interval in [Duration::from_secs(60), Duration::from_millis(15)] {
        let (fire_tx, fire_rx) = flume::unbounded();
        let (counts_tx, counts_rx) = flume::unbounded::<Counts>();
        let driver = std::thread::spawn(move || {
            for total in [5, 10] {
                (0..5).for_each(|_| fire_tx.send(due_now()).unwrap());
                let mut requests = 0;
                while requests < total {
                    let counts = counts_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                    assert!(counts.requests >= requests, "{requests}, then {counts:?}");
                    requests = counts.requests;
                }
                assert_eq!(requests, total);
                // Several more messages with the same number.
                for _ in 0..5 {
                    let counts = counts_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                    assert_eq!(counts.requests, total);
                }
            }
        });
        let snapshots = run_worker(
            |config| {
                config.metrics_interval = snapshot_interval;
                config.counting = Some(Counting {
                    tx: counts_tx,
                    interval: Duration::from_millis(10),
                });
            },
            fire_rx,
            None,
            |_, _| std::future::ready(()),
        );
        driver.join().unwrap();
        let requests = snapshots.iter().map(|s| s.counts.requests).sum::<u64>();
        assert_eq!(requests, 10);
    }
}

/// Counts come shortly before each check of the coordinator, also after a request
/// that has blocked the worker for a while. A busy machine can delay them, but not
/// each time.
#[test]
fn a_worker_that_was_stuck_tells_its_counts_in_the_same_cadence_again() {
    let ms = Duration::from_millis;
    let in_cadence = |_| {
        let (fire_tx, fire_rx) = flume::unbounded();
        let (control_tx, control_rx) = flume::unbounded();
        let (counts_tx, counts_rx) = flume::unbounded::<Counts>();
        let start = Instant::now();
        control_tx
            .send(WorkerControl::Start {
                at: start,
                measure_from: start,
            })
            .unwrap();
        let driver = std::thread::spawn(move || {
            counts_rx.recv().unwrap();
            fire_tx.send(due_now()).unwrap();
            // Late, because of the request, and then on time.
            counts_rx.recv().unwrap();
            counts_rx.recv().unwrap();
            let last = start.elapsed();
            drop(control_tx);
            last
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
            move |_, _| async move { std::thread::sleep(ms(150)) },
        );
        // At 90 ms, about 240 ms and 290 ms.
        let last = driver.join().unwrap();
        (ms(289)..ms(300)).contains(&last)
    };
    assert!((0..10).any(in_cadence));
}

/// Otherwise nobody could see what was measured while it waits for answers.
#[test]
fn a_worker_reports_when_the_sending_ends() {
    let (fire_tx, fire_rx) = flume::unbounded();
    let (control_tx, control_rx) = flume::unbounded();
    let (metrics_tx, metrics_rx) = flume::unbounded::<MetricsSnapshot>();
    // The second one is not answered.
    (0..2).for_each(|_| fire_tx.send(due_now()).unwrap());
    let driver = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        let stop = WorkerControl::Stop { at: Instant::now() };
        control_tx.send(stop).unwrap();
        let report = metrics_rx.recv_timeout(Duration::from_secs(5));
        control_tx.send(WorkerControl::Abort).unwrap();
        (report, metrics_rx.recv_timeout(Duration::from_secs(5)))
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
    );
    let (report, end) = driver.join().unwrap();
    let report = report.expect("a report before the end");
    assert_eq!((report.counts.requests, report.in_flight_count), (1, 1));
    assert_eq!(report.connections, Some(IN_USE));
    assert_eq!(end.unwrap().abandoned_requests, 1);
}

#[test]
fn an_overloaded_worker_still_completes_requests_and_reports() {
    // The fire channel is never empty while the test runs, and every request
    // occupies the core for a while.
    let (fire_tx, fire_rx) = flume::bounded(1024);
    let (metrics_tx, metrics_rx) = flume::unbounded::<MetricsSnapshot>();
    let feeder = std::thread::spawn(move || while fire_tx.send(due_now()).is_ok() {});
    let (control_tx, control_rx) = flume::unbounded();
    let driver = std::thread::spawn(move || {
        let reports: Vec<_> = (0..5)
            .map(|_| metrics_rx.recv_timeout(Duration::from_secs(10)))
            .collect();
        control_tx.send(WorkerControl::Abort).unwrap();
        reports
    });
    run_worker(
        |config| {
            config.metrics_tx = metrics_tx;
            config.control_rx = control_rx;
            config.metrics_interval = Duration::from_millis(50);
        },
        fire_rx,
        None,
        |_, _| async {
            let start = Instant::now();
            while start.elapsed() < Duration::from_micros(100) {
                std::hint::spin_loop();
            }
        },
    );
    for report in driver.join().unwrap() {
        let report = report.expect("report while overloaded");
        assert!(report.counts.requests > 0, "requests must keep completing");
        // Work that cannot be done stays in the channel.
        assert!(report.in_flight_count < 100, "{}", report.in_flight_count);
    }
    feeder.join().unwrap();
}

#[test]
fn waiting_for_the_core_counts_as_client_delay() {
    // Both requests are due at once, but the first blocks the core for 50ms.
    let block = Duration::from_millis(50);
    let snapshots = run_worker(
        |_| {},
        queued(2),
        None,
        move |_, _| async move { std::thread::sleep(block) },
    );
    let snapshot = snapshots.last().unwrap();
    assert_eq!(snapshot.latency_histogram.len(), 2);
    assert_eq!(snapshot.service_time_histogram.len(), 2);
    let block_ns = block.as_nanos() as u64;
    // The second request waited 50ms and then took 50ms itself.
    assert!(snapshot.latency_histogram.max() >= 2 * block_ns);
    assert!(snapshot.service_time_histogram.min() >= block_ns * 99 / 100);
    assert!(snapshot.total_delay_max_ns >= block_ns);
}

#[test]
fn an_abort_counts_requests_still_in_the_channel() {
    let (control_tx, control_rx) = flume::unbounded();
    control_tx.send(WorkerControl::Abort).unwrap();
    let snapshots = run_worker(
        |config| config.control_rx = control_rx,
        queued(100),
        None,
        |_, _| std::future::ready(()),
    );
    assert_eq!(outcomes(&snapshots), (0, 0, 0, 100));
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
    let (fire_tx, fire_rx) = flume::bounded(1024);
    let feeder = std::thread::spawn(move || while fire_tx.send(due_now()).is_ok() {});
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
    let rt = compio::runtime::RuntimeBuilder::new().build().unwrap();
    rt.block_on(io_worker_loop(
        config,
        SimpleGenerator::get(vec!["http://original.test/".into()]),
        Rc::new(CountingTransformer(taken)),
        Rc::new(executor),
        WorkerMetrics::without_warmup(HdrMetricsCollector::new(0, vec![], false)),
        Rc::new(NoopEventRecorder) as Rc<dyn EventRecorder>,
        Rc::new(InFlightLimit::new(None)),
    ));
    feeder.join().unwrap();
    // One batch, which is limited to 50us.
    assert!(max_backlog.get() < 500, "{}", max_backlog.get());
}

/// Counts recycled snapshots, and optionally panics when recording.
struct SpyCollector {
    inner: HdrMetricsCollector,
    recycled: Rc<Cell<u32>>,
    panics: bool,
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
        self.inner.snapshot()
    }
    fn recycle(&self, spent: MetricsSnapshot) {
        self.recycled.set(self.recycled.get() + 1);
        self.inner.recycle(spent);
    }
}

fn run_with_spy(config: IoWorkerConfig, panics: bool) -> u32 {
    let recycled = Rc::new(Cell::new(0));
    let spy = SpyCollector {
        inner: HdrMetricsCollector::new(0, vec![], false),
        recycled: recycled.clone(),
        panics,
    };
    let rt = compio::runtime::RuntimeBuilder::new().build().unwrap();
    rt.block_on(io_worker_loop(
        config,
        SimpleGenerator::get(vec!["http://original.test/".into()]),
        Rc::new(NoopTransformer),
        Rc::new(MockExecutor::new()),
        WorkerMetrics::without_warmup(spy),
        Rc::new(NoopEventRecorder) as Rc<dyn EventRecorder>,
        Rc::new(InFlightLimit::new(None)),
    ));
    recycled.get()
}

#[test]
fn a_panicking_metrics_collector_ends_the_worker() {
    // Neither the channel nor the clock would end it.
    let (fire_tx, fire_rx) = flume::unbounded();
    fire_tx.send(due_now()).unwrap();
    let (metrics_tx, _metrics_rx) = flume::unbounded();
    let config = common::worker_config(fire_rx, metrics_tx, 0, Duration::from_secs(3600));
    let run = std::panic::AssertUnwindSafe(|| run_with_spy(config, true));
    let payload = std::panic::catch_unwind(run).unwrap_err();
    let message = payload.downcast_ref::<&str>().copied();
    assert_eq!(message, Some("deliberate panic"));
}

#[test]
fn returned_snapshots_reach_the_collector() {
    let (fire_tx, fire_rx) = flume::unbounded();
    let (metrics_tx, metrics_rx) = flume::unbounded::<MetricsSnapshot>();
    let (recycle_tx, recycle_rx) = flume::unbounded();
    let driver = std::thread::spawn(move || {
        for _ in 0..3 {
            let mut spent = metrics_rx.recv().unwrap();
            spent.clear_histograms();
            recycle_tx.send(spent).unwrap();
        }
        // One more report, so that the last one is picked up.
        metrics_rx.recv().unwrap();
        metrics_rx.recv().unwrap();
        drop(fire_tx);
    });
    let mut config = common::worker_config(fire_rx, metrics_tx, 0, Duration::from_millis(10));
    config.recycle_rx = recycle_rx;
    assert_eq!(run_with_spy(config, false), 3);
    driver.join().unwrap();
}

#[test]
fn the_first_window_does_not_include_the_setup_time() {
    let (control_tx, control_rx) = flume::unbounded();
    let (fire_tx, fire_rx) = flume::bounded(1);
    let driver = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        let start = Instant::now();
        control_tx
            .send(WorkerControl::Start {
                at: start,
                measure_from: start,
            })
            .unwrap();
        fire_tx.send(due_now()).unwrap();
        start
    });
    let snapshots = run_worker(
        |config| config.control_rx = control_rx,
        fire_rx,
        None,
        |_, _| std::future::ready(()),
    );
    let start = driver.join().unwrap();
    assert_eq!(outcomes(&snapshots).0, 1);
    assert!(snapshots[0].window_start >= start);
}

/// A generator that needs a while keeps the queue full.
struct SlowGenerator {
    inner: SimpleGenerator,
    /// Told about each call, before it takes its time.
    called: flume::Sender<()>,
}

impl RequestGenerator for SlowGenerator {
    type Spec = HttpRequestSpec;

    fn generate(&mut self, ctx: &RequestContext) -> Result<HttpRequestSpec, GenerateError> {
        let _ = self.called.send(());
        std::thread::sleep(Duration::from_millis(100));
        self.inner.generate(ctx)
    }
}

#[test]
fn queued_requests_are_abandoned_when_somebody_stops_the_test() {
    let (fire_tx, fire_rx) = flume::bounded(1000);
    let (control_tx, control_rx) = flume::unbounded();
    let (metrics_tx, metrics_rx) = flume::unbounded();
    let start = Instant::now();
    let measure_from = start + Duration::from_millis(100);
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
    let (called_tx, called_rx) = flume::unbounded();
    let stopping = std::thread::spawn(move || {
        // From the first call: the worker may be late.
        called_rx.recv().unwrap();
        std::thread::sleep(Duration::from_millis(250));
        control_tx.send(WorkerControl::AbandonLate).unwrap();
        std::thread::sleep(Duration::from_millis(250));
        // The timer thread was not done yet.
        (0..7).for_each(|_| fire(measure_from));
        control_tx
            .send(WorkerControl::Stop { at: Instant::now() })
            .unwrap();
    });

    let mut config = common::worker_config(fire_rx, metrics_tx, 0, Duration::from_millis(100));
    config.control_rx = control_rx;
    config.drain_timeout = Duration::from_secs(60);
    let collector = || Rc::new(HdrMetricsCollector::new(0, vec![], false));
    let metrics = WorkerMetrics {
        measured: collector(),
        warmup: Some(collector()),
    };
    let rt = compio::runtime::RuntimeBuilder::new().build().unwrap();
    rt.block_on(io_worker_loop(
        config,
        SlowGenerator {
            inner: SimpleGenerator::get(vec!["http://mock.test/".into()]),
            called: called_tx,
        },
        Rc::new(NoopTransformer),
        Rc::new(MockExecutor::new()),
        metrics,
        Rc::new(NoopEventRecorder) as Rc<dyn EventRecorder>,
        Rc::new(InFlightLimit::new(None)),
    ));
    stopping.join().unwrap();
    let elapsed = start.elapsed();
    assert!(elapsed < Duration::from_secs(10), "{elapsed:?}");

    let (mut finished, mut abandoned) = ([0, 0], [0, 0]);
    for report in metrics_rx.drain() {
        let phase = usize::from(!report.warmup);
        finished[phase] += report.counts.requests;
        abandoned[phase] += report.abandoned_requests;
    }
    assert!(finished[0] >= 1, "{finished:?}");
    assert_eq!(finished[1], 0);
    assert_eq!([finished[0] + abandoned[0], abandoned[1]], [300, 207]);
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
    let (fire_tx, fire_rx) = flume::unbounded();
    let (control_tx, control_rx) = flume::unbounded();
    let (metrics_tx, metrics_rx) = flume::unbounded();
    let start = Instant::now() - Duration::from_secs(1);
    let begin = WorkerControl::Start {
        at: start,
        measure_from: start,
    };
    control_tx.send(begin).unwrap();
    control_tx.send(WorkerControl::AbandonLate).unwrap();
    let arrive = move || {
        let due = Instant::now() - HANDOUT_LEAD * 2;
        let request = ScheduledRequest {
            intended_time: due,
            sent_time: due,
        };
        fire_tx.send(request).unwrap();
        let stop = WorkerControl::Stop { at: Instant::now() };
        control_tx.send(stop).unwrap();
    };

    let mut config = common::worker_config(fire_rx, metrics_tx, 0, Duration::from_secs(60));
    config.control_rx = control_rx;
    let rt = compio::runtime::RuntimeBuilder::new().build().unwrap();
    rt.block_on(io_worker_loop(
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
    ));
    let snapshots: Vec<_> = metrics_rx.drain().collect();
    assert_eq!(outcomes(&snapshots), (0, 0, 0, 1));
}

/// During each of its calls, which take a while, the timer thread ends the test.
struct StoppedMeanwhile {
    call_takes: Duration,
    control_tx: flume::Sender<WorkerControl>,
    calls: Rc<std::cell::Cell<u32>>,
}

impl RequestGenerator for StoppedMeanwhile {
    type Spec = HttpRequestSpec;

    fn generate(&mut self, ctx: &RequestContext) -> Result<HttpRequestSpec, GenerateError> {
        self.calls.set(self.calls.get() + 1);
        let stop = WorkerControl::Stop { at: Instant::now() };
        self.control_tx.send(stop).unwrap();
        std::thread::sleep(self.call_takes);
        SimpleGenerator::get(vec!["http://mock.test/".into()]).generate(ctx)
    }
}

/// Run a worker with such a generator. Returns the number of calls, and of
/// requests that were completed and abandoned.
fn stopped_during_a_call(
    call_takes: Duration,
    drain_timeout: Duration,
    requests: usize,
    request_takes: Duration,
) -> (u32, u64, u64) {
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
    let calls = Rc::new(std::cell::Cell::new(0));
    let generator = StoppedMeanwhile {
        call_takes,
        control_tx,
        calls: calls.clone(),
    };
    let rt = compio::runtime::RuntimeBuilder::new().build().unwrap();
    rt.block_on(io_worker_loop(
        config,
        generator,
        Rc::new(NoopTransformer),
        Rc::new(FnExecutor(move |_, _| compio::time::sleep(request_takes))),
        WorkerMetrics::without_warmup(HdrMetricsCollector::new(0, vec![], false)),
        Rc::new(NoopEventRecorder) as Rc<dyn EventRecorder>,
        Rc::new(InFlightLimit::new(None)),
    ));
    let snapshots: Vec<_> = metrics_rx.drain().collect();
    let (completed, _, _, abandoned) = outcomes(&snapshots);
    (calls.get(), completed, abandoned)
}

/// Another call could take as long as the first one.
#[test]
fn a_worker_that_learns_late_of_the_end_starts_nothing_more() {
    let ms = Duration::from_millis;
    let (calls, completed, abandoned) = stopped_during_a_call(ms(50), ms(0), 5, ms(0));
    assert_eq!(calls, 1);
    assert_eq!(completed + abandoned, 5);
}

/// The time for that begins when the worker can use it.
#[test]
fn a_worker_that_learns_late_of_the_end_still_waits_for_its_requests() {
    let ms = Duration::from_millis;
    let outcome = stopped_during_a_call(ms(1000), ms(900), 1, ms(10));
    assert_eq!(outcome, (1, 1, 0));
}

/// What was handed out early counts, also if the test is stopped then. Not all of
/// these have to be on time on a busy machine.
#[test]
fn a_stop_does_not_abandon_requests_that_are_on_time() {
    let due_in_ms: Vec<u64> = (1..=20).map(|i| i * 10).collect();
    let (fire_rx, _) = queued_early(&due_in_ms);
    let (control_tx, control_rx) = flume::unbounded();
    control_tx.send(WorkerControl::AbandonLate).unwrap();
    control_tx
        .send(WorkerControl::Stop { at: Instant::now() })
        .unwrap();
    let snapshots = run_worker(
        |config| config.control_rx = control_rx,
        fire_rx,
        None,
        |_, _| std::future::ready(()),
    );
    let (completed, _, _, abandoned) = outcomes(&snapshots);
    assert!(completed > 0);
    assert_eq!(completed + abandoned, 20);
}

/// The whole test has passed by the time the worker gets its first turn.
#[test]
fn a_worker_that_comes_late_loses_nothing() {
    let ms = Duration::from_millis;
    let start = Instant::now() - ms(1000);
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
    control_tx
        .send(WorkerControl::Stop { at: Instant::now() })
        .unwrap();

    let mut config = common::worker_config(fire_rx, metrics_tx, 0, ms(200));
    config.control_rx = control_rx;
    let collector = || Rc::new(HdrMetricsCollector::new(0, vec![], false));
    let logged = Rc::new(RefCell::new(Vec::new()));
    let rt = compio::runtime::RuntimeBuilder::new().build().unwrap();
    rt.block_on(io_worker_loop(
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
    ));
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
    log: Rc<std::cell::RefCell<String>>,
    /// Keeps the worker running until the first update.
    fire_tx: std::cell::RefCell<Option<flume::Sender<ScheduledRequest>>>,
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
    let (metrics_tx, _metrics_rx) = flume::unbounded();
    let (control_tx, control_rx) = flume::unbounded();
    let (fire_tx, fire_rx) = flume::unbounded();
    for _ in 0..3 {
        fire_tx.send(due_now()).unwrap();
    }
    let mut config = common::worker_config(fire_rx, metrics_tx, 0, Duration::from_secs(60));
    config.control_rx = control_rx;
    let log = Rc::new(std::cell::RefCell::new(String::new()));
    let rt = compio::runtime::RuntimeBuilder::new().build().unwrap();
    let start = Instant::now();
    rt.block_on(io_worker_loop(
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
    ));
    // A slow machine may start the requests in several batches.
    let log = log.borrow();
    assert_eq!(log.matches('x').count(), 3, "{log}");
    assert!(log.starts_with('x') && log.contains('u'), "{log}");
    // Nothing else happens until the next report, which is due in a minute.
    assert!(start.elapsed() < Duration::from_secs(30));
}

/// A closed fire channel with requests that are due this many milliseconds from
/// now, although they are there already.
fn queued_early(due_in_ms: &[u64]) -> (flume::Receiver<ScheduledRequest>, Vec<Instant>) {
    let (tx, rx) = flume::unbounded();
    let now = Instant::now();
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
    let (fire_rx, due) = queued_early(&[3, 3, 4, 30, 31]);
    let starts = Rc::new(std::cell::RefCell::new(Vec::new()));
    let log = starts.clone();
    let snapshots = run_worker(
        |_| {},
        fire_rx,
        None,
        move |_, _| {
            log.borrow_mut().push(Instant::now());
            async {}
        },
    );
    assert_eq!(outcomes(&snapshots), (5, 0, 0, 0));
    let starts = starts.borrow();
    for (start, due) in starts.iter().zip(&due) {
        assert!(start >= due, "{:?} too early", *due - *start);
    }
    // The time of a test goes by when requests were sent, not handed out.
    let last_start = snapshots.iter().filter_map(|s| s.last_start).max().unwrap();
    assert!((due[4]..=starts[4]).contains(&last_start));
    // The wait is no delay of anybody.
    let sum = |f: fn(&MetricsSnapshot) -> u64| snapshots.iter().map(f).sum::<u64>();
    assert_eq!(sum(|s| s.timer_delay_sum_ns), 0);
    let whole = sum(|s| s.total_delay_sum_ns);
    assert_eq!(
        sum(|s| s.worker_delay_sum_ns) + sum(|s| s.task_delay_sum_ns),
        whole
    );
    let lateness: Duration = starts.iter().zip(&due).map(|(s, d)| *s - *d).sum();
    assert!(whole <= lateness.as_nanos() as u64);
    assert!(sum(|s| s.handout_lead_sum_ns) >= 70_000_000);
}

#[test]
fn completions_are_handled_while_the_next_request_waits_for_its_time() {
    let (fire_rx, due) = queued_early(&[0, 1000]);
    let ends = Rc::new(std::cell::RefCell::new(Vec::new()));
    let log = ends.clone();
    run_worker(
        |_| {},
        fire_rx,
        None,
        move |_, _| {
            let log = log.clone();
            async move {
                compio::time::sleep(Duration::from_millis(20)).await;
                log.borrow_mut().push(Instant::now());
            }
        },
    );
    assert!(ends.borrow()[0] < due[1]);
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
    let steps = Rc::new(std::cell::RefCell::new(Vec::new()));
    let log = steps.clone();
    // Always writable, so that each step takes one turn of the runtime and no more.
    let socket = Rc::new(std::os::unix::net::UnixDatagram::unbound().unwrap());
    let schedstat = Rc::new(std::fs::File::open("/proc/thread-self/schedstat").unwrap());
    let snapshots = run_worker(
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
#[test]
#[cfg(target_os = "linux")]
fn completions_are_handled_while_the_worker_polls_for_a_due_time() {
    let us = Duration::from_micros;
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

#[test]
fn a_worker_does_not_give_up_requests_before_they_are_due() {
    let (fire_tx, fire_rx) = flume::unbounded();
    let (control_tx, control_rx) = flume::unbounded();
    let timer = std::thread::spawn(move || {
        // The worker is waiting by then.
        std::thread::sleep(Duration::from_millis(100));
        let sent_time = Instant::now();
        let intended_time = sent_time + HANDOUT_LEAD;
        let request = ScheduledRequest {
            intended_time,
            sent_time,
        };
        fire_tx.send(request).unwrap();
        control_tx
            .send(WorkerControl::Stop { at: Instant::now() })
            .unwrap();
        intended_time
    });
    let snapshots = run_worker(
        |config| {
            config.drain_timeout = Duration::ZERO;
            config.control_rx = control_rx;
        },
        fire_rx,
        None,
        |_, _| async {},
    );
    let due = timer.join().unwrap();
    let (completed, _, _, abandoned) = outcomes(&snapshots);
    assert_eq!(completed + abandoned, 1);
    assert!(snapshots.last().unwrap().window_end >= due);
}

#[test]
fn an_abort_counts_requests_that_are_not_due_yet() {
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
    );
    assert_eq!(outcomes(&snapshots), (1, 0, 0, 2));
}
