//! End-to-end integration tests for the timer thread + I/O worker architecture.
//!
//! These tests wire up the full architecture (timer thread dispatching to
//! I/O workers with event loops of their own) without using run_test() — they
//! construct the components directly. This validates the architecture
//! independent of the engine wiring.
//!
//! The threads are started as the engine starts them, through
//! `netanvil_clock::thread`. The thread of the test is on a simulated clock
//! (`netanvil_clock::sim`), so they are tasks of that thread and run while it
//! waits for them. The tests take no time, and what they count is exact.

mod common;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use netanvil_clock::sim::{self, Sim};
use netanvil_clock::thread::{self, JoinHandle, Outcome};
use netanvil_core::io_worker::{io_worker_loop, WorkerMetrics};
use netanvil_core::timer_thread::{self, WorkerLink, FIRE_CHANNEL_CAPACITY};
use netanvil_core::{Breaks, ConstantRateScheduler, ScheduledRequest, TimerCommand};
use netanvil_http::{NoopTransformer, SimpleGenerator};
use netanvil_metrics::HdrMetricsCollector;
use netanvil_types::{
    EventRecorder, ExecutionResult, HttpRequestSpec, MetricsSnapshot, NoopEventRecorder,
    RequestContext, RequestExecutor, RequestScheduler, TimingBreakdown,
};

fn secs(secs: u64) -> Duration {
    Duration::from_secs(secs)
}

fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

/// What a worker takes to end after its last snapshot: `CLOSE_TURNS` times
/// `CLOSE_TURN` of the worker.
const CLOSING: Duration = Duration::from_millis(20);

// ---------------------------------------------------------------------------
// Mock executor for integration tests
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

/// A collector whose windows are those of the clock of the requests.
fn collector() -> HdrMetricsCollector {
    let mut collector = HdrMetricsCollector::new(0, vec![], false);
    collector.set_clock(netanvil_clock::now);
    collector
}

/// The timer thread and its I/O workers.
struct Threads {
    cmd_tx: flume::Sender<TimerCommand>,
    metrics_rxs: Vec<flume::Receiver<MetricsSnapshot>>,
    timer: JoinHandle,
    workers: Vec<JoinHandle>,
}

/// What became of them.
struct Ended {
    /// When the timer thread ended, on the simulated clock.
    timer: Duration,
    /// When the last worker ended.
    workers: Duration,
    /// The requests in each snapshot of each worker.
    requests: Vec<Vec<u64>>,
}

/// Spin up the full timer thread + N I/O worker architecture. The schedules
/// start now.
fn spawn_full_architecture(
    num_workers: usize,
    rps_per_worker: f64,
    duration: Duration,
    metrics_interval: Duration,
) -> Threads {
    let start = netanvil_clock::now();

    // Create schedulers
    let mut schedulers: Vec<Box<dyn RequestScheduler>> = Vec::new();
    for _ in 0..num_workers {
        schedulers.push(Box::new(ConstantRateScheduler::new(
            rps_per_worker,
            start,
            Some(duration),
        )));
    }

    // Create fire channels
    let mut links = Vec::new();
    let mut fire_rxs = Vec::new();
    for _ in 0..num_workers {
        let (tx, rx) = flume::bounded::<ScheduledRequest>(FIRE_CHANNEL_CAPACITY);
        links.push(WorkerLink {
            fire_tx: tx,
            // The workers stop when the timer drops their fire channel.
            control_tx: flume::unbounded().0,
        });
        fire_rxs.push(rx);
    }

    // Timer command channel
    let (cmd_tx, cmd_rx) = flume::unbounded();

    // Spawn I/O workers
    let mut workers = Vec::new();
    let mut metrics_rxs = Vec::new();

    for (core_id, fire_rx) in fire_rxs.into_iter().enumerate() {
        let (metrics_tx, metrics_rx) = flume::unbounded();
        metrics_rxs.push(metrics_rx);

        let thread = thread::spawn_event_loop(
            format!("test-io-{core_id}"),
            || compio::runtime::RuntimeBuilder::new().build(),
            move || async move {
                let generator = SimpleGenerator::get(vec!["http://mock.test/".into()]);
                let executor = MockExecutor::new();

                io_worker_loop(
                    common::worker_config(fire_rx, metrics_tx, core_id, metrics_interval),
                    generator,
                    Rc::new(NoopTransformer),
                    Rc::new(executor),
                    WorkerMetrics::without_warmup(collector()),
                    Rc::new(NoopEventRecorder) as Rc<dyn EventRecorder>,
                    Rc::new(netanvil_core::in_flight::InFlightLimit::new(None)),
                )
                .await;
            },
            |ended: Outcome<std::io::Result<()>>| ended.unwrap().unwrap(),
        )
        .unwrap();

        workers.push(thread);
    }

    // Spawn timer thread
    let timer = thread::spawn_owned(
        "test-timer".into(),
        move || {
            let stats = timer_thread::TimerStats::new(links.len());
            timer_thread::timer_task(schedulers, links, cmd_rx, stats, None, Breaks::none())
        },
        |ended: Outcome<()>| ended.unwrap(),
    )
    .unwrap();

    Threads {
        cmd_tx,
        metrics_rxs,
        timer,
        workers,
    }
}

impl Threads {
    /// Send what `command` makes when the clock is this far from its start.
    fn send_at(
        &self,
        sim: &Sim,
        offset: Duration,
        command: impl FnOnce() -> TimerCommand + 'static,
    ) {
        let cmd_tx = self.cmd_tx.clone();
        sim.at(offset, move || cmd_tx.send(command()).unwrap());
    }

    /// Wait for the timer thread, and then for the workers to finish
    /// processing.
    fn join(self, sim: &Sim) -> Ended {
        self.timer.join().unwrap();
        let timer = sim.elapsed();
        for worker in self.workers {
            worker.join().unwrap();
        }
        let workers = sim.elapsed();
        let requests = |rx: &flume::Receiver<MetricsSnapshot>| {
            rx.drain()
                .map(|snapshot| snapshot.counts.requests)
                .collect()
        };
        Ended {
            timer,
            workers,
            requests: self.metrics_rxs.iter().map(requests).collect(),
        }
    }
}

impl Ended {
    /// The requests of each worker.
    fn per_worker(&self) -> Vec<u64> {
        self.requests.iter().map(|own| own.iter().sum()).collect()
    }

    fn total(&self) -> u64 {
        self.per_worker().iter().sum()
    }
}

#[test]
fn timer_plus_workers_achieve_target_rate() {
    // 2 workers at 250 RPS each (500 total) for 2 seconds.
    let sim = Sim::start();
    let threads = spawn_full_architecture(2, 250.0, secs(2), ms(200));
    let ended = threads.join(&sim);

    assert_eq!(ended.per_worker(), [500, 500]);
    // The timer thread ends with its schedules, and the workers after it.
    assert_eq!(ended.timer, secs(2));
    assert_eq!(ended.workers, secs(2) + CLOSING);
}

#[test]
fn timer_plus_workers_rate_change_mid_test() {
    // Start at 100 RPS/worker (200 total), after 1s change to 400 RPS/worker (800 total).
    // Duration 2s.
    let sim = Sim::start();
    let threads = spawn_full_architecture(2, 100.0, secs(2), ms(200));
    // After 1 second, quadruple the rate (total 800 → per worker 400)
    threads.send_at(&sim, secs(1), || TimerCommand::UpdateRate {
        rps: 800.0,
        at: netanvil_clock::now(),
    });
    let ended = threads.join(&sim);

    // What a worker reports every 200 ms: a request per 10 ms before the
    // change and one per 2.5 ms from then on, and nothing more at its end.
    let windows = vec![20, 20, 20, 20, 20, 80, 80, 80, 80, 80, 0];
    assert_eq!(ended.requests, [windows.clone(), windows]);
    assert_eq!(ended.total(), 200 + 800);
}

#[test]
fn timer_plus_workers_stop_command() {
    // Long duration (60s) but stop after 500ms — verify clean shutdown.
    let sim = Sim::start();
    let threads = spawn_full_architecture(2, 100.0, secs(60), ms(100));
    threads.send_at(&sim, ms(500), || TimerCommand::Stop {
        at: netanvil_clock::now(),
    });
    let ended = threads.join(&sim);

    // The timer thread stops at once, and the workers when they are done.
    assert_eq!(ended.timer, ms(500));
    assert_eq!(ended.workers, ms(500) + CLOSING);
    // A request per 10 ms for each worker. The one that is due at the instant
    // of the stop had been handed out, and is in the last snapshot.
    let windows = vec![10, 10, 10, 10, 10, 1];
    assert_eq!(ended.requests, [windows.clone(), windows]);
    assert_eq!(ended.total(), 102);
}

#[test]
fn timer_plus_workers_distribute_load_evenly() {
    // 4 workers at 100 RPS each for 1 second — each gets its 100 requests.
    let sim = Sim::start();
    let threads = spawn_full_architecture(4, 100.0, secs(1), ms(200));
    let ended = threads.join(&sim);

    assert_eq!(ended.per_worker(), [100; 4]);
}

#[test]
fn timer_plus_workers_metrics_snapshots_flow() {
    // Verify that periodic metrics snapshots arrive from workers throughout the test.
    let sim = Sim::start();
    let threads = spawn_full_architecture(2, 200.0, secs(2), ms(200));
    let ended = threads.join(&sim);

    // Each worker has produced one every 200 ms, with the 40 requests of that
    // time, and one more at its end.
    let mut snapshots = vec![40; 10];
    snapshots.push(0);
    assert_eq!(ended.requests, [snapshots.clone(), snapshots]);
}

#[test]
fn timer_plus_workers_coordinated_omission_tracking() {
    // Verify that the intended_time in Fire messages is correctly propagated
    // to the RequestContext, giving accurate coordinated omission data.
    //
    // We check this by verifying that the delay from intended_time to
    // actual_time is the time that the request was late when the worker got it
    // (the timer dispatches the intended time, the worker records the actual
    // dispatch time).

    // Use a capturing executor to verify the context
    struct ContextCapture {
        contexts: RefCell<Vec<(Instant, Instant)>>,
    }

    impl RequestExecutor for ContextCapture {
        type Spec = HttpRequestSpec;
        type PacketSource = netanvil_types::NoopPacketSource;

        async fn execute(
            &self,
            _spec: &HttpRequestSpec,
            context: &RequestContext,
        ) -> ExecutionResult {
            self.contexts
                .borrow_mut()
                .push((context.intended_time, context.actual_time));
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

    sim::run(async {
        let (fire_tx, fire_rx) = flume::bounded::<ScheduledRequest>(128);
        let (metrics_tx, _metrics_rx) = flume::unbounded();

        let start = netanvil_clock::now();
        let intended_time = start - ms(100); // in the past

        fire_tx
            .send(ScheduledRequest {
                intended_time,
                sent_time: intended_time,
            })
            .unwrap();
        // The worker has time to process the request and to run its task
        // before it is told that there are no more.
        sim::after(ms(200), move || drop(fire_tx));

        let generator = SimpleGenerator::get(vec!["http://mock.test/".into()]);
        let executor = ContextCapture {
            contexts: RefCell::new(Vec::new()),
        };
        let exec_rc = Rc::new(executor);

        io_worker_loop(
            common::worker_config(fire_rx, metrics_tx, 0, secs(10)),
            generator,
            Rc::new(NoopTransformer),
            exec_rc.clone(),
            WorkerMetrics::without_warmup(collector()),
            Rc::new(NoopEventRecorder) as Rc<dyn EventRecorder>,
            Rc::new(netanvil_core::in_flight::InFlightLimit::new(None)),
        )
        .await;

        // One request was executed, with the intended_time of the Fire message.
        // The worker took it at once, which was 100ms after it was due.
        assert_eq!(*exec_rc.contexts.borrow(), [(intended_time, start)]);
        assert_eq!(sim::elapsed(), ms(200) + CLOSING);
    });
}
