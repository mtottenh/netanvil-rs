//! Tests of the coordinator against channels instead of real threads.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

use netanvil_core::coordinator::{Coordinator, ProgressUpdate};
use netanvil_core::handle::{IoWorkerHandle, ThreadEvent, ThreadExit};
use netanvil_core::timer_thread::{TimerStats, TimerThreadHandle};
use netanvil_core::{TimerCommand, WorkerCommand, WorkerControl};
use netanvil_metrics::HdrMetricsCollector;
use netanvil_types::{
    ExecutionResult, HoldCommand, MetricsCollector, MetricsSnapshot, MetricsSummary,
    RateController, RateDecision, SaturationAssessment, TimingBreakdown,
};

/// 100 rps until the first tick, then 1000.
struct JumpingRate(f64);

impl RateController for JumpingRate {
    fn update(&mut self, _summary: &MetricsSummary) -> RateDecision {
        self.0 = 1000.0;
        RateDecision { target_rps: self.0 }
    }
    fn current_rate(&self) -> f64 {
        self.0
    }
}

/// The far ends of the coordinator's channels, for one worker.
struct Fake {
    coordinator: Coordinator,
    metrics_tx: flume::Sender<MetricsSnapshot>,
    recycle_rx: flume::Receiver<MetricsSnapshot>,
    control_rx: flume::Receiver<WorkerControl>,
    command_rx: flume::Receiver<TimerCommand>,
    events_tx: flume::Sender<ThreadEvent>,
    progress: Rc<RefCell<Vec<ProgressUpdate>>>,
    timer_stats: TimerStats,
}

fn fake(duration: Duration) -> Fake {
    let (metrics_tx, metrics_rx) = flume::unbounded();
    let (recycle_tx, recycle_rx) = flume::unbounded();
    let (control_tx, control_rx) = flume::unbounded();
    let (command_tx, command_rx) = flume::unbounded();
    let (events_tx, events_rx) = flume::unbounded();
    let timer_stats = TimerStats::new();
    let mut coordinator = Coordinator::new(
        Box::new(JumpingRate(100.0)),
        vec![IoWorkerHandle {
            metrics_rx,
            recycle_tx,
            control_tx,
            thread: None,
            core_id: 0,
        }],
        TimerThreadHandle {
            command_tx,
            thread: None,
            stats: timer_stats.clone(),
        },
        events_rx,
        Instant::now(),
        duration,
        Duration::from_millis(200),
    );
    let progress = Rc::new(RefCell::new(Vec::new()));
    let seen = progress.clone();
    coordinator.on_progress(move |update| seen.borrow_mut().push(update.clone()));
    Fake {
        coordinator,
        metrics_tx,
        recycle_rx,
        control_rx,
        command_rx,
        events_tx,
        progress,
        timer_stats,
    }
}

impl Fake {
    fn thread_exits(&self, error: Option<&str>) {
        let exit = ThreadExit {
            thread: "fake".into(),
            error: error.map(String::from),
        };
        self.events_tx.send(ThreadEvent::Exited(exit)).unwrap();
    }
}

/// Metrics of `n` requests that took 1ms and were started on time.
fn snapshot(n: u64) -> MetricsSnapshot {
    let collector = HdrMetricsCollector::new(0, vec![], false);
    let now = Instant::now();
    for request_id in 0..n {
        collector.record(&ExecutionResult {
            request_id,
            intended_time: now,
            sent_time: now,
            actual_time: now,
            dispatch_time: now,
            timing: TimingBreakdown {
                total: Duration::from_millis(1),
                ..Default::default()
            },
            status: Some(200),
            bytes_sent: 0,
            response_size: 0,
            error: None,
            response_headers: None,
            response_body: None,
        });
    }
    collector.snapshot()
}

#[test]
fn achieved_rate_refers_to_the_elapsed_time_and_the_target_in_force() {
    let mut fake = fake(Duration::from_millis(100));
    fake.metrics_tx.send(snapshot(5)).unwrap();
    fake.thread_exits(None);
    fake.thread_exits(None);
    let result = fake.coordinator.run().unwrap();

    // The only tick ends a window at 100 rps and starts one at 1000 rps. It is
    // shorter than the smoothing window.
    let progress = fake.progress.borrow();
    let elapsed = progress[0].elapsed.as_secs_f64();
    let requests = progress[0].current_rps * elapsed;
    assert!((4.9..7.5).contains(&requests), "{requests}");
    // 5 of the 10 requests that were due in 100ms.
    let achieved = progress[0].saturation.rate_achievement;
    assert!((achieved - 0.5).abs() < 1e-6, "{achieved}");
    let achieved = result.saturation.rate_achievement;
    assert!((achieved - 0.5).abs() < 1e-6, "{achieved}");
}

#[test]
fn load_withheld_at_the_in_flight_limit_shows_in_the_final_assessment() {
    let mut fake = fake(Duration::from_millis(10));
    let mut withheld = snapshot(100);
    withheld.in_flight_drops = 900;
    fake.metrics_tx.send(withheld).unwrap();
    fake.thread_exits(None);
    fake.thread_exits(None);
    let result = fake.coordinator.run().unwrap();
    assert_eq!(result.saturation.in_flight_drops, 900);
    assert_eq!(
        result.saturation.assessment,
        SaturationAssessment::ServerSaturated
    );
}

#[test]
fn the_summary_shows_that_a_server_never_answered() {
    let mut fake = fake(Duration::from_millis(10));
    let mut unanswered = snapshot(0);
    unanswered.abandoned_requests = 42;
    unanswered.in_flight_count = 42;
    fake.metrics_tx.send(unanswered).unwrap();
    fake.thread_exits(None);
    fake.thread_exits(None);
    let result = fake.coordinator.run().unwrap();
    let summary = netanvil_core::Report::new(&result).to_string();
    let line = summary.lines().find(|l| l.contains("Abandoned"));
    assert!(line.is_some_and(|l| l.contains("42")), "{summary}");
    assert!(summary.contains("SERVER SATURATED"), "{summary}");
}

#[test]
fn warmup_reaches_the_controller_but_not_the_results() {
    let mut fake = fake(Duration::from_millis(100));
    fake.coordinator.warmup_duration(Duration::from_millis(50));
    let mut warmup = snapshot(7);
    warmup.warmup = true;
    fake.metrics_tx.send(warmup.clone()).unwrap();
    fake.metrics_tx.send(snapshot(5)).unwrap();
    fake.coordinator.tick();
    assert_eq!(fake.progress.borrow()[0].window.total_requests, 12);

    // Arrives with the final reports.
    fake.metrics_tx.send(warmup).unwrap();
    fake.thread_exits(None);
    fake.thread_exits(None);
    let result = fake.coordinator.run().unwrap();
    assert_eq!(result.total_requests, 5);
    assert_eq!(result.duration, Duration::from_millis(50));
    assert_eq!(result.request_rate, 100.0);
}

#[test]
fn consumed_histograms_go_back_to_the_worker_empty() {
    let mut fake = fake(Duration::from_secs(1));
    fake.metrics_tx.send(snapshot(3)).unwrap();
    fake.coordinator.tick();
    let spent = fake.recycle_rx.try_recv().unwrap();
    assert!(spent.latency_histogram.is_empty());
    assert!(spent.service_time_histogram.is_empty());
    assert!(spent.response_size_histogram.is_empty());
}

#[test]
fn a_failed_thread_aborts_all_others() {
    let mut fake = fake(Duration::from_secs(3600));
    fake.thread_exits(Some("deliberate"));
    fake.thread_exits(None);
    let error = fake.coordinator.run().unwrap_err();
    assert!(error.to_string().contains("deliberate"), "{error}");
    let aborted = |c: &TimerCommand| matches!(c, TimerCommand::Abort);
    assert!(fake.command_rx.drain().any(|c| aborted(&c)));
    assert!(matches!(
        fake.control_rx.try_recv(),
        Ok(WorkerControl::Abort)
    ));
}

#[test]
fn a_thread_that_does_not_stop_costs_one_grace_period_but_not_the_result() {
    let mut fake = fake(Duration::from_millis(10));
    let mut warmup = snapshot(7);
    warmup.warmup = true;
    fake.metrics_tx.send(warmup).unwrap();
    let mut last = snapshot(5);
    last.generator_errors = 1;
    last.abandoned_requests = 2;
    fake.metrics_tx.send(last).unwrap();
    // The other thread has not reported what became of 30 of them.
    fake.timer_stats
        .dispatched
        .store(45, std::sync::atomic::Ordering::Relaxed);
    fake.thread_exits(None); // only one of two
    let start = Instant::now();
    let result = fake.coordinator.run().unwrap();
    let elapsed = start.elapsed().as_secs_f64();
    assert!((5.0..8.0).contains(&elapsed), "{elapsed}");
    assert_eq!(result.total_requests, 5);
    assert_eq!(result.stuck_threads, 1);
    assert_eq!(result.abandoned_requests, 32);
    assert_eq!(
        result.saturation.assessment,
        SaturationAssessment::ClientSaturated
    );
    let summary = netanvil_core::Report::new(&result).to_string();
    assert!(summary.contains("INCOMPLETE: 1 thread"), "{summary}");
    // It ends as soon as it gets the message.
    let aborted = |c: WorkerControl| matches!(c, WorkerControl::Abort);
    assert!(fake.control_rx.drain().any(aborted));
}

#[test]
fn a_stop_command_reaches_busy_workers_directly() {
    let mut fake = fake(Duration::from_secs(3600));
    let (tx, rx) = flume::unbounded();
    fake.coordinator.set_external_commands(rx);
    fake.coordinator.tick();
    assert!(fake.control_rx.is_empty());
    tx.send(WorkerCommand::Stop).unwrap();
    fake.coordinator.tick();
    let message = fake.control_rx.try_recv();
    assert!(matches!(message, Ok(WorkerControl::AbandonQueued)));
}

#[test]
fn invalid_external_rates_are_ignored() {
    let mut fake = fake(Duration::from_secs(1));
    let (tx, rx) = flume::unbounded();
    fake.coordinator.set_external_commands(rx);
    for rps in [f64::NAN, f64::INFINITY, -1.0] {
        tx.send(WorkerCommand::UpdateRate(rps)).unwrap();
        tx.send(WorkerCommand::Hold(HoldCommand::Hold(rps)))
            .unwrap();
    }
    // The controller stays in charge.
    assert_eq!(fake.coordinator.tick().target_rps, 1000.0);
    let rates: Vec<_> = fake.command_rx.drain().collect();
    assert!(
        matches!(rates[..], [TimerCommand::UpdateRate(1000.0)]),
        "{rates:?}"
    );

    tx.send(WorkerCommand::Hold(HoldCommand::Hold(0.0)))
        .unwrap();
    assert_eq!(fake.coordinator.tick().target_rps, 0.0);
}

#[test]
fn a_ramp_is_judged_by_the_target_in_force() {
    // One tick, at the end. 100 rps were in force, the controller now wants 1000.
    let mut fake = fake(Duration::from_millis(200));
    fake.timer_stats.dispatched.store(20, Relaxed);
    fake.metrics_tx.send(snapshot(20)).unwrap();
    fake.thread_exits(None);
    fake.thread_exits(None);
    fake.coordinator.run().unwrap();
    let progress = fake.progress.borrow();
    assert_eq!(progress[0].target_rps, 1000.0);
    assert_eq!(
        progress[0].saturation.assessment,
        SaturationAssessment::Healthy
    );
}

#[test]
fn the_latest_in_flight_count_is_kept_between_reports() {
    let mut fake = fake(Duration::from_secs(1));
    for count in [3, 7] {
        let mut report = snapshot(1);
        report.in_flight_count = count;
        report.in_flight_capacity = 50;
        fake.metrics_tx.send(report).unwrap();
    }
    fake.coordinator.tick();
    fake.coordinator.tick();
    for update in fake.progress.borrow().iter() {
        assert_eq!(update.saturation.in_flight_count, 7);
        assert_eq!(update.saturation.in_flight_capacity, 50);
    }
}

#[test]
fn drops_during_the_warmup_are_not_in_the_result() {
    let mut fake = fake(Duration::from_millis(1000));
    fake.coordinator.warmup_duration(Duration::from_millis(100));
    fake.timer_stats.dropped.store(7, Relaxed);
    let dropped = fake.timer_stats.dropped.clone();
    let later = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(600));
        dropped.fetch_add(3, Relaxed);
    });
    fake.thread_exits(None);
    fake.thread_exits(None);
    let result = fake.coordinator.run().unwrap();
    later.join().unwrap();
    assert_eq!(result.saturation.backpressure_drops, 3);
}

#[test]
fn a_test_stopped_during_the_warmup_has_no_drops() {
    let mut fake = fake(Duration::from_secs(3600));
    fake.coordinator.warmup_duration(Duration::from_secs(1800));
    fake.timer_stats.dropped.store(7, Relaxed);
    let (tx, rx) = flume::unbounded();
    fake.coordinator.set_external_commands(rx);
    tx.send(WorkerCommand::Stop).unwrap();
    fake.thread_exits(None);
    fake.thread_exits(None);
    let result = fake.coordinator.run().unwrap();
    assert_eq!(result.saturation.backpressure_drops, 0);
}

/// The summary after a test in which `report` was all a worker had to say.
fn summary_of(report: MetricsSnapshot) -> String {
    let mut fake = fake(Duration::from_millis(10));
    fake.metrics_tx.send(report).unwrap();
    fake.thread_exits(None);
    fake.thread_exits(None);
    netanvil_core::Report::new(&fake.coordinator.run().unwrap()).to_string()
}

#[test]
fn the_summary_does_not_blame_the_server_for_the_in_flight_limit_alone() {
    let mut withheld = snapshot(1000);
    withheld.in_flight_drops = 180;
    let summary = summary_of(withheld.clone());
    assert!(summary.contains("--max-in-flight"), "{summary}");
    assert!(!summary.contains("SERVER SATURATED"), "{summary}");

    // Not the only sign: raising the limit would not help.
    withheld.abandoned_requests = 500;
    withheld.in_flight_count = 500;
    let summary = summary_of(withheld);
    assert!(!summary.contains("--max-in-flight"), "{summary}");
    assert!(summary.contains("SERVER SATURATED"), "{summary}");
    assert!(summary.contains("unfinished at the end"), "{summary}");
}
