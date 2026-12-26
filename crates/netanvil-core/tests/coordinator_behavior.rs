//! Tests of the coordinator against channels instead of real threads.
//!
//! The coordinator runs on the thread of the test, on a simulated clock
//! (`netanvil_clock::sim`). What its threads and the user would do meanwhile is
//! scheduled before, and happens while the coordinator waits. So the tests take
//! no time, and the times that they check are exact. Only tests of what the
//! machine does itself are on the real clock: see the end of the file.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use netanvil_clock::sim::Sim;
use netanvil_core::coordinator::{Coordinator, ProgressUpdate};
use netanvil_core::handle::{IoWorkerHandle, ThreadEvent, ThreadExit};
use netanvil_core::timer_thread::{TimerStats, TimerThreadHandle};
use netanvil_core::{
    Limits, Stretch, TimerCommand, WorkerCommand, WorkerControl, WorkersObserver, WorkersUpdate,
};
use netanvil_metrics::HdrMetricsCollector;
use netanvil_types::target::Targets;
use netanvil_types::{
    ConnectionUse, Counts, Criterion, ExecutionResult, HoldCommand, MetricsCollector,
    MetricsSnapshot, MetricsSummary, RateController, RateDecision, SaturationAssessment,
    ServerSignal, TimingBreakdown,
};

/// As `LIMIT_CHECK_INTERVAL` of the coordinator.
const LIMIT_CHECK: Duration = Duration::from_millis(100);

/// As `EXIT_GRACE` of the thread watcher.
const EXIT_GRACE: Duration = Duration::from_secs(5);

fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

fn now() -> Instant {
    netanvil_clock::now()
}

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
    fn warnings(&self) -> Vec<String> {
        vec!["a signal was missing".into()]
    }
}

/// The far ends of the coordinator's channels, for one worker.
struct Fake {
    coordinator: Coordinator,
    metrics_tx: flume::Sender<MetricsSnapshot>,
    counts_tx: flume::Sender<Counts>,
    recycle_rx: flume::Receiver<MetricsSnapshot>,
    control_rx: flume::Receiver<WorkerControl>,
    command_rx: flume::Receiver<TimerCommand>,
    events_tx: flume::Sender<ThreadEvent>,
    progress: Rc<RefCell<Vec<ProgressUpdate>>>,
    timer_stats: TimerStats,
}

/// A coordinator of a test that starts now.
fn fake(duration: Duration) -> Fake {
    fake_with(duration, ms(200))
}

fn fake_with(duration: Duration, control_interval: Duration) -> Fake {
    let (metrics_tx, metrics_rx) = flume::unbounded();
    let (counts_tx, counts_rx) = flume::unbounded();
    let (recycle_tx, recycle_rx) = flume::unbounded();
    let (control_tx, control_rx) = flume::unbounded();
    let (command_tx, command_rx) = flume::unbounded();
    let (events_tx, events_rx) = flume::unbounded();
    let timer_stats = TimerStats::new(1);
    let mut coordinator = Coordinator::new(
        Box::new(JumpingRate(100.0)),
        vec![IoWorkerHandle {
            metrics_rx,
            counts_rx,
            recycle_tx,
            control_tx,
            thread: None,
            core_id: 0,
            cpu: None,
        }],
        TimerThreadHandle {
            command_tx,
            thread: None,
            stats: timer_stats.clone(),
        },
        events_rx,
        now(),
        duration,
        control_interval,
    );
    let progress = Rc::new(RefCell::new(Vec::new()));
    let seen = progress.clone();
    coordinator.on_progress(move |update| seen.borrow_mut().push(update.clone()));
    Fake {
        coordinator,
        metrics_tx,
        counts_tx,
        recycle_rx,
        control_rx,
        command_rx,
        events_tx,
        progress,
        timer_stats,
    }
}

/// What a thread says when it ends.
fn exit(error: Option<&str>) -> ThreadEvent {
    ThreadEvent::Exited(ThreadExit {
        thread: "fake".into(),
        error: error.map(String::from),
    })
}

impl Fake {
    fn thread_exits(&self, error: Option<&str>) {
        self.events_tx.send(exit(error)).unwrap();
    }

    /// Let the worker tell how many requests it has counted when the clock is
    /// this far from its start.
    fn counts_at(&self, sim: &Sim, offset: Duration, requests: u64) {
        let counts_tx = self.counts_tx.clone();
        let counts = Counts {
            requests,
            ..Default::default()
        };
        sim.at(offset, move || counts_tx.send(counts).unwrap());
    }
}

/// Metrics of `n` requests that took 1ms and were started on time.
fn snapshot(n: u64) -> MetricsSnapshot {
    let collector = HdrMetricsCollector::new(0, vec![], false);
    let now = now();
    for request_id in 0..n {
        collector.record(&ExecutionResult {
            request_id,
            intended_time: now,
            sent_time: now,
            actual_time: now,
            dispatch_time: now,
            timing: TimingBreakdown {
                total: ms(1),
                ..Default::default()
            },
            status: Some(200),
            bytes_sent: 0,
            bytes_received: 0,
            response_size: 0,
            error: None,
            response_headers: None,
            response_body: None,
        });
    }
    let mut snapshot = collector.snapshot();
    // The collector itself asks the real clock.
    (snapshot.window_start, snapshot.window_end) = (now, now);
    snapshot
}

#[test]
fn achieved_rate_refers_to_the_elapsed_time_and_the_target_in_force() {
    let _sim = Sim::start();
    let mut fake = fake(ms(100));
    fake.metrics_tx.send(snapshot(5)).unwrap();
    fake.thread_exits(None);
    fake.thread_exits(None);
    let result = fake.coordinator.run().unwrap();

    // The only tick ends a window at 100 rps and starts one at 1000 rps. It is
    // shorter than the smoothing window.
    let progress = fake.progress.borrow();
    assert_eq!(progress.len(), 1);
    assert_eq!(progress[0].elapsed, ms(100));
    assert_eq!(progress[0].current_rps, 50.0);
    // 5 of the 10 requests that were due in 100ms.
    assert_eq!(progress[0].saturation.rate_achievement, 0.5);
    assert_eq!(result.saturation.rate_achievement, 0.5);
}

#[test]
fn load_withheld_at_the_in_flight_limit_shows_in_the_final_assessment() {
    let _sim = Sim::start();
    let mut fake = fake(ms(10));
    let mut withheld = snapshot(100);
    withheld.counts.in_flight_drops = 900;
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
fn a_server_that_never_answered_is_saturated() {
    let _sim = Sim::start();
    let mut fake = fake(ms(10));
    let mut unanswered = snapshot(0);
    unanswered.abandoned_requests = 42;
    unanswered.in_flight_count = 42;
    fake.metrics_tx.send(unanswered).unwrap();
    fake.thread_exits(None);
    fake.thread_exits(None);
    let result = fake.coordinator.run().unwrap();
    assert_eq!(result.abandoned_requests, 42);
    assert_eq!(
        result.saturation.assessment,
        SaturationAssessment::ServerSaturated
    );
}

#[test]
fn warmup_reaches_the_controller_but_not_the_results() {
    let sim = Sim::start();
    let mut fake = fake(ms(100));
    fake.coordinator.warmup_duration(ms(50));
    let mut warmup = snapshot(7);
    warmup.warmup = true;
    warmup.last_start = Some(now() + Duration::from_secs(1));
    fake.metrics_tx.send(warmup.clone()).unwrap();
    fake.metrics_tx.send(snapshot(5)).unwrap();
    fake.coordinator.tick();
    assert_eq!(fake.progress.borrow()[0].window.total_requests, 12);

    // Arrives with the final reports.
    fake.metrics_tx.send(warmup).unwrap();
    fake.thread_exits(None);
    fake.thread_exits(None);
    let result = fake.coordinator.run().unwrap();
    assert_eq!(sim.elapsed(), ms(100));
    assert_eq!(result.total_requests, 5);
    assert_eq!(result.duration, ms(50));
    assert_eq!(result.request_rate, 100.0);
}

/// Snapshots are merged in the ticks, which can be far apart.
#[test]
fn limits_wait_neither_for_a_snapshot_nor_for_a_tick() {
    let sim = Sim::start();
    let planned = Duration::from_secs(20);
    let mut fake = fake_with(planned, planned);
    fake.coordinator.set_limits(Limits {
        requests: Some(10),
        ..Default::default()
    });
    // Each includes the one before: 4 and 9 are not 13. There are checks in
    // between.
    fake.counts_at(&sim, ms(250), 4);
    fake.counts_at(&sim, ms(500), 9);
    fake.counts_at(&sim, ms(750), 10);
    let metrics_tx = fake.metrics_tx.clone();
    sim.at(ms(750), move || metrics_tx.send(snapshot(10)).unwrap());
    fake.thread_exits(None);
    fake.thread_exits(None);
    let result = fake.coordinator.run().unwrap();
    // The first check after the limit was reached.
    assert_eq!(sim.elapsed(), 8 * LIMIT_CHECK);
    assert_eq!(result.total_requests, 10);
}

/// A command wakes the coordinator between two checks. If the next ones were
/// counted from then, they would come just before the workers report instead of
/// after.
#[test]
fn commands_do_not_move_the_checks_of_limits() {
    let sim = Sim::start();
    let mut fake = fake(ms(3000));
    fake.coordinator.set_limits(Limits {
        requests: Some(10),
        ..Default::default()
    });
    let (tx, rx) = flume::unbounded();
    fake.coordinator.set_external_commands(rx);
    fake.thread_exits(None);
    fake.thread_exits(None);
    // The ticks are at 200 and 400 ms.
    let command_tx = tx.clone();
    sim.at(ms(250), move || {
        let command = WorkerCommand::UpdateMetadata(vec![]);
        command_tx.send(command).unwrap();
    });
    fake.counts_at(&sim, ms(290), 10);
    fake.coordinator.run().unwrap();
    // The check after the command, which is not at 350 ms.
    assert_eq!(sim.elapsed(), 3 * LIMIT_CHECK);
}

/// The wait for answers can be long, and what was sent is known before.
#[test]
fn progress_is_complete_while_a_test_that_reached_a_limit_waits() {
    let sim = Sim::start();
    let mut fake = fake(Duration::from_secs(5));
    fake.coordinator.set_drain_timeout(Duration::from_secs(5));
    fake.coordinator.set_limits(Limits {
        failures: Some(50),
        ..Default::default()
    });
    let errors = 50;
    fake.counts_tx
        .send(Counts {
            requests: errors,
            errors,
            ..Default::default()
        })
        .unwrap();
    let mut last = snapshot(errors);
    last.counts.errors = errors;
    last.in_flight_count = 1;
    // The worker reports when it hears of the end. Both threads end 600 ms
    // later.
    let (metrics_tx, events_tx) = (fake.metrics_tx.clone(), fake.events_tx.clone());
    fake.coordinator.on_drain(move || {
        metrics_tx.send(last).unwrap();
        netanvil_clock::sim::after(ms(600), move || {
            for _ in 0..2 {
                events_tx.send(exit(None)).unwrap();
            }
        });
    });
    let result = fake.coordinator.run().unwrap();
    assert_eq!(sim.elapsed(), ms(600));
    let progress = fake.progress.borrow();
    // The tick that found the limit reached, at the start, and one more when
    // the time for the last reports was over.
    let shown_at: Vec<_> = progress.iter().map(|update| update.elapsed).collect();
    assert_eq!(shown_at, [Duration::ZERO, LIMIT_CHECK]);
    let shown = progress.last().unwrap();
    assert_eq!(shown.counts.errors, errors, "{shown:?}");
    let signals = &shown.saturation.server_signals;
    assert_eq!(*signals, [ServerSignal::Errors], "{shown:?}");
    assert_eq!(result.total_errors, errors);
}

/// Whatever arrives in or after which tick.
#[test]
fn every_snapshot_is_in_the_total_once() {
    let _sim = Sim::start();
    let mut fake = fake(ms(100));
    for sizes in [[1, 2], [4, 8], [16, 32]] {
        for size in sizes {
            fake.metrics_tx.send(snapshot(size)).unwrap();
            let mut warmup = snapshot(100);
            warmup.warmup = true;
            fake.metrics_tx.send(warmup).unwrap();
        }
        fake.coordinator.tick();
    }
    let windows: Vec<_> = fake.progress.borrow_mut().drain(..).collect();
    let in_windows: Vec<_> = windows.iter().map(|w| w.window.total_requests).collect();
    assert_eq!(in_windows, [203, 212, 248]);
    let totals: Vec<_> = windows.iter().map(|w| w.counts.requests).collect();
    assert_eq!(totals, [3, 15, 63]);
    // After the last tick.
    let metrics_tx = fake.metrics_tx.clone();
    fake.coordinator
        .on_drain(move || metrics_tx.send(snapshot(64)).unwrap());
    fake.thread_exits(None);
    fake.thread_exits(None);
    let result = fake.coordinator.run().unwrap();
    assert_eq!(result.total_requests, 127);
    assert_eq!(result.histograms.response_time.len(), 127);
}

#[test]
fn consumed_histograms_go_back_to_the_worker_empty() {
    let _sim = Sim::start();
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
    let sim = Sim::start();
    let mut fake = fake(Duration::from_secs(3600));
    fake.thread_exits(Some("deliberate"));
    fake.thread_exits(None);
    let error = fake.coordinator.run().unwrap_err();
    assert!(error.to_string().contains("deliberate"), "{error}");
    // At once.
    assert_eq!(sim.elapsed(), Duration::ZERO);
    let aborted = |c: &TimerCommand| matches!(c, TimerCommand::Abort);
    assert!(fake.command_rx.drain().any(|c| aborted(&c)));
    assert!(matches!(
        fake.control_rx.try_recv(),
        Ok(WorkerControl::Abort)
    ));
}

#[test]
fn a_thread_that_does_not_stop_costs_one_grace_period_but_not_the_result() {
    let sim = Sim::start();
    let begin = sim.now();
    let planned = ms(10);
    let mut fake = fake(planned);
    let warmup_length = ms(5);
    fake.coordinator.warmup_duration(warmup_length);
    let mut warmup = snapshot(7);
    warmup.warmup = true;
    fake.metrics_tx.send(warmup).unwrap();
    let mut last = snapshot(5);
    last.counts.generator_errors = 1;
    last.abandoned_requests = 2;
    fake.metrics_tx.send(last).unwrap();
    // The other thread has not reported what became of 30 of them.
    fake.timer_stats.count_dispatched(0, 7, begin);
    let measured = begin + 2 * warmup_length;
    fake.timer_stats.count_dispatched(0, 38, measured);
    fake.thread_exits(None); // only one of two
    let result = fake.coordinator.run().unwrap();
    assert_eq!(sim.elapsed(), planned + EXIT_GRACE);
    assert_eq!(result.total_requests, 5);
    assert_eq!(result.stuck_threads, 1);
    assert_eq!(result.abandoned_requests, 32);
    assert_eq!(
        result.saturation.assessment,
        SaturationAssessment::ClientSaturated
    );
    let error = result.incomplete.as_deref().unwrap();
    assert!(error.starts_with("1 threads did not stop"), "{error}");
    assert!(!result.judge(&[]).passed);
    // It ends as soon as it gets the message.
    let aborted = |c: WorkerControl| matches!(c, WorkerControl::Abort);
    assert!(fake.control_rx.drain().any(aborted));
}

/// A worker that is told to end at once can do so before the timer thread sends
/// its last requests.
#[test]
fn requests_that_no_worker_has_seen_are_abandoned() {
    let _sim = Sim::start();
    let mut fake = fake(ms(10));
    fake.metrics_tx.send(snapshot(5)).unwrap();
    fake.timer_stats.count_dispatched(0, 14, now());
    fake.thread_exits(None);
    fake.thread_exits(None);
    let result = fake.coordinator.run().unwrap();
    assert_eq!((result.total_requests, result.abandoned_requests), (5, 9));
}

/// A stop can come during the warmup or soon after it, when some of those are
/// still unanswered.
#[test]
fn requests_of_the_warmup_are_not_abandoned() {
    let sim = Sim::start();
    let start = sim.now();
    let mut fake = fake(Duration::from_secs(3600));
    let warmup = Duration::from_secs(1800);
    fake.coordinator.warmup_duration(warmup);
    fake.timer_stats.count_dispatched(0, 20, start);
    fake.timer_stats
        .count_dispatched(0, 9, start + warmup + Duration::from_secs(1));
    let mut of_warmup = snapshot(6);
    of_warmup.warmup = true;
    fake.metrics_tx.send(of_warmup).unwrap();
    fake.metrics_tx.send(snapshot(5)).unwrap();
    let (tx, rx) = flume::unbounded();
    fake.coordinator.set_external_commands(rx);
    tx.send(WorkerCommand::StopNow).unwrap();
    fake.thread_exits(None);
    fake.thread_exits(None);
    let result = fake.coordinator.run().unwrap();
    assert_eq!((result.total_requests, result.abandoned_requests), (5, 4));
}

#[test]
fn live_throughput_does_not_depend_on_the_warmup() {
    let _sim = Sim::start();
    let duration = ms(1000);
    let mut fake = fake_with(duration, duration);
    fake.coordinator.warmup_duration(ms(900));
    let mut report = snapshot(1);
    report.counts.bytes_sent = 125_000;
    report.counts.bytes_received = 250_000;
    fake.metrics_tx.send(report).unwrap();
    fake.thread_exits(None);
    fake.thread_exits(None);
    fake.coordinator.run().unwrap();
    let progress = fake.progress.borrow();
    let update = progress.last().unwrap();
    assert_eq!((update.elapsed, update.measured), (ms(1000), ms(100)));
    // One megabit and two in the 100 ms after the warmup.
    assert_eq!(update.throughput_mbps(), (10.0, 20.0));
}

#[test]
fn a_stop_command_reaches_busy_workers_directly() {
    let _sim = Sim::start();
    let mut fake = fake(Duration::from_secs(3600));
    let (tx, rx) = flume::unbounded();
    fake.coordinator.set_external_commands(rx);
    fake.coordinator.tick();
    assert!(fake.control_rx.is_empty());
    tx.send(WorkerCommand::Stop).unwrap();
    fake.coordinator.tick();
    let message = fake.control_rx.try_recv();
    assert!(matches!(message, Ok(WorkerControl::AbandonLate)));
}

#[test]
fn the_end_of_the_load_elsewhere_cuts_nothing_off() {
    let _sim = Sim::start();
    let mut fake = fake(Duration::from_secs(3600));
    let (tx, rx) = flume::unbounded();
    fake.coordinator.set_external_commands(rx);
    fake.metrics_tx.send(snapshot(5)).unwrap();
    tx.send(WorkerCommand::EndLoad).unwrap();
    fake.thread_exits(None);
    fake.thread_exits(None);
    let result = fake.coordinator.run().unwrap();
    assert_eq!((result.total_requests, result.incomplete), (5, None));
    assert!(fake.control_rx.is_empty());
    let mut commands = fake.command_rx.drain();
    assert!(commands.any(|c| matches!(c, TimerCommand::Stop { .. })));
}

#[test]
fn invalid_external_rates_are_ignored() {
    let _sim = Sim::start();
    let mut fake = fake(Duration::from_secs(1));
    let (tx, rx) = flume::unbounded();
    fake.coordinator.set_external_commands(rx);
    for rps in [f64::NAN, f64::INFINITY, -1.0] {
        tx.send(WorkerCommand::Hold(HoldCommand::Hold(rps)))
            .unwrap();
    }
    // The controller stays in charge.
    assert_eq!(fake.coordinator.tick().target_rps, 1000.0);
    let rates: Vec<_> = fake.command_rx.drain().collect();
    assert!(
        matches!(rates[..], [TimerCommand::UpdateRate { rps, .. }] if rps == 1000.0),
        "{rates:?}"
    );

    tx.send(WorkerCommand::Hold(HoldCommand::Hold(0.0)))
        .unwrap();
    assert_eq!(fake.coordinator.tick().target_rps, 0.0);
}

#[test]
fn a_ramp_is_judged_by_the_target_in_force() {
    // One tick, at the end. 100 rps were in force, the controller now wants 1000.
    let _sim = Sim::start();
    let mut fake = fake(ms(200));
    fake.timer_stats.count_dispatched(0, 20, now());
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
    let _sim = Sim::start();
    let mut fake = fake(Duration::from_secs(1));
    for count in [3, 7] {
        let mut report = snapshot(1);
        report.in_flight_count = count;
        report.in_flight_capacity = 50;
        report.connections = Some(ConnectionUse {
            open: count - 2,
            waiting: 2,
            at_file_limit: true,
            has_streams: false,
        });
        fake.metrics_tx.send(report).unwrap();
    }
    fake.coordinator.tick();
    fake.coordinator.tick();
    for update in fake.progress.borrow().iter() {
        assert_eq!(update.saturation.in_flight_count, 7);
        assert_eq!(update.saturation.in_flight_capacity, 50);
        let connections = update.saturation.connections.unwrap();
        assert_eq!((connections.open, connections.waiting), (5, 2));
        assert!(connections.at_file_limit);
    }
}

/// They are about a moment, and the result is about the whole test.
#[test]
fn a_result_does_not_tell_who_waited_at_the_end() {
    let _sim = Sim::start();
    let mut report = snapshot(5);
    report.connections = Some(ConnectionUse {
        waiting: 3,
        ..Default::default()
    });
    assert_eq!(result_of(report).saturation.connections, None);
}

/// What the observer of the workers was told, and when progress came.
struct Listener(Rc<RefCell<Vec<String>>>);

impl WorkersObserver for Listener {
    fn is_interested(&self) -> bool {
        true
    }

    fn update(&mut self, update: &WorkersUpdate) {
        let requests: Vec<_> = update.workers.iter().map(|w| w.counts.requests).collect();
        self.0.borrow_mut().push(format!("workers {requests:?}"));
    }

    fn new_targets(&mut self, targets: &Targets) {
        let targets = targets.names();
        self.0.borrow_mut().push(format!("targets {targets:?}"));
    }
}

#[test]
fn the_observer_hears_of_the_workers_before_the_progress() {
    let _sim = Sim::start();
    let mut fake = fake(Duration::from_secs(1));
    let told = Rc::new(RefCell::new(Vec::new()));
    fake.coordinator
        .watch_workers(Box::new(Listener(told.clone())));
    let (commands, received) = flume::unbounded();
    fake.coordinator.set_external_commands(received);
    let also = told.clone();
    fake.coordinator
        .on_progress(move |_| also.borrow_mut().push("progress".into()));
    fake.metrics_tx.send(snapshot(4)).unwrap();
    fake.metrics_tx.send(snapshot(3)).unwrap();
    fake.coordinator.tick();
    let targets = Targets::from(vec!["http://other/".to_string()]);
    commands
        .send(WorkerCommand::UpdateTargets(targets))
        .unwrap();
    fake.coordinator.tick();
    let expected = [
        "workers [7]",
        "progress",
        "targets [\"http://other/\"]",
        "workers [0]",
        "progress",
    ];
    assert_eq!(*told.borrow(), expected);
}

/// What was due in the time between two ticks, and in the time that the workers tell of.
struct Due(Rc<RefCell<Vec<[Stretch; 2]>>>);

impl WorkersObserver for Due {
    fn is_interested(&self) -> bool {
        false
    }

    fn update(&mut self, update: &WorkersUpdate) {
        self.0.borrow_mut().push([update.time, update.reported]);
    }
}

/// Also if the workers have reported just before the rate changes.
#[test]
fn a_report_is_compared_with_the_rate_of_its_time() {
    let _sim = Sim::start();
    let mut fake = fake(Duration::from_millis(200));
    let due = Rc::new(RefCell::new(Vec::new()));
    fake.coordinator.watch_workers(Box::new(Due(due.clone())));
    let (commands, received) = flume::unbounded();
    fake.coordinator.set_external_commands(received);
    fake.metrics_tx.send(snapshot(1)).unwrap();
    netanvil_clock::blocking::sleep(ms(5));
    let faster = WorkerCommand::Hold(HoldCommand::Hold(1e6));
    commands.send(faster).unwrap();
    fake.thread_exits(None);
    fake.thread_exits(None);
    fake.coordinator.run().unwrap();
    let [time, reported] = due.borrow()[0];
    assert!(time.due > 1_000.0, "{time:?}");
    let expected = 100.0 * reported.length.as_secs_f64();
    assert!((reported.due - expected).abs() < 1e-6, "{reported:?}");
}

/// When a request was due decides whether it belongs to the warmup. The
/// coordinator can be late for the end of it, and so can the timer.
#[test]
fn drops_during_the_warmup_are_not_in_the_result() {
    let sim = Sim::start();
    let start = sim.now();
    let mut fake = fake(ms(500));
    let warmup = ms(400);
    fake.coordinator.warmup_duration(warmup);
    let measured = start + warmup + ms(50);
    // Before the coordinator could notice the end of the warmup.
    fake.timer_stats.count_drops(0, 3, measured);
    let stats = fake.timer_stats.clone();
    sim.at(ms(450), move || stats.count_drops(0, 7, start));
    fake.thread_exits(None);
    fake.thread_exits(None);
    let result = fake.coordinator.run().unwrap();
    assert_eq!(fake.timer_stats.total().dropped, 10);
    assert_eq!(result.saturation.backpressure_drops, 3);
}

/// A backlog that is sent after the end belongs to the test. The usual delay of
/// a request does not make a test longer, or no rate would ever be reached.
#[test]
fn the_time_of_a_test_includes_requests_that_were_sent_late() {
    let _sim = Sim::start();
    let planned = ms(100);
    let duration_with = |last_start: Instant, fake: &mut Fake| {
        let mut report = snapshot(5);
        report.last_start = Some(last_start);
        fake.metrics_tx.send(report).unwrap();
        // One that was not late.
        fake.metrics_tx.send(snapshot(5)).unwrap();
        fake.thread_exits(None);
        fake.thread_exits(None);
        fake.coordinator.run().unwrap().duration
    };
    let mut on_time = fake(planned);
    let last = now() + planned + Duration::from_micros(50);
    assert_eq!(duration_with(last, &mut on_time), planned);

    let mut late = fake(planned);
    let delay = ms(150);
    assert_eq!(duration_with(now() + delay, &mut late), delay);
}

/// Even if the coordinator wakes up late for the start.
#[test]
fn drops_right_after_the_start_are_in_the_result() {
    let sim = Sim::start();
    let mut fake = fake(ms(100));
    fake.coordinator.warmup_duration(Duration::ZERO);
    fake.timer_stats.count_drops(0, 3, now() + ms(1));
    sim.advance(ms(20));
    fake.thread_exits(None);
    fake.thread_exits(None);
    let result = fake.coordinator.run().unwrap();
    assert_eq!(result.saturation.backpressure_drops, 3);
}

#[test]
fn a_test_stopped_during_the_warmup_has_no_drops() {
    let _sim = Sim::start();
    let mut fake = fake(Duration::from_secs(3600));
    fake.coordinator.warmup_duration(Duration::from_secs(1800));
    fake.timer_stats.count_drops(0, 7, now());
    let (tx, rx) = flume::unbounded();
    fake.coordinator.set_external_commands(rx);
    tx.send(WorkerCommand::Stop).unwrap();
    fake.thread_exits(None);
    fake.thread_exits(None);
    let result = fake.coordinator.run().unwrap();
    assert_eq!(result.saturation.backpressure_drops, 0);
}

#[test]
fn the_time_of_a_stopped_test_ends_with_the_stop() {
    let sim = Sim::start();
    let start = sim.now();
    let mut fake = fake(Duration::from_secs(3600));
    let (tx, rx) = flume::unbounded();
    fake.coordinator.set_external_commands(rx);
    // Something that takes long, after the timer has been told to stop.
    fake.coordinator
        .on_progress(|_| netanvil_clock::blocking::sleep(ms(300)));
    fake.metrics_tx.send(snapshot(5)).unwrap();
    sim.at(ms(100), move || tx.send(WorkerCommand::Stop).unwrap());
    fake.thread_exits(None);
    fake.thread_exits(None);
    let result = fake.coordinator.run().unwrap();
    assert_eq!(sim.elapsed(), ms(400));
    let stops: Vec<_> = fake
        .command_rx
        .drain()
        .filter_map(|command| match command {
            TimerCommand::Stop { at } => Some(at),
            _ => None,
        })
        .collect();
    // When the command was carried out, and again at the end.
    assert_eq!(stops, [start + ms(100); 2]);
    assert_eq!(result.duration, ms(100));
}

#[test]
fn a_test_that_was_stopped_does_not_pass() {
    let _sim = Sim::start();
    let mut fake = fake(Duration::from_secs(3600));
    let (tx, rx) = flume::unbounded();
    fake.coordinator.set_external_commands(rx);
    fake.metrics_tx.send(snapshot(5)).unwrap();
    tx.send(WorkerCommand::Stop).unwrap();
    fake.thread_exits(None);
    fake.thread_exits(None);
    let result = fake.coordinator.run().unwrap();
    assert!(result.incomplete.as_ref().unwrap().contains("stopped"));
    let verdict = result.judge(&[]);
    assert!(verdict.criteria.iter().all(|c| c.met));
    assert!(!verdict.passed);
}

/// The result of a test in which `report` was all a worker had to say.
fn result_of(report: MetricsSnapshot) -> netanvil_core::TestResult {
    let mut fake = fake(ms(10));
    fake.metrics_tx.send(report).unwrap();
    fake.thread_exits(None);
    fake.thread_exits(None);
    fake.coordinator.run().unwrap()
}

#[test]
fn warnings_about_the_rate_are_notes_of_the_verdict() {
    let _sim = Sim::start();
    let verdict = result_of(snapshot(5)).judge(&[]);
    assert!(verdict.passed);
    assert_eq!(verdict.notes, ["a signal was missing"]);
}

#[test]
fn a_test_with_an_incomplete_event_log_does_not_pass() {
    let _sim = Sim::start();
    let mut report = snapshot(5);
    assert!(result_of(report.clone()).judge(&[]).passed);
    report.counts.event_log_drops = 3;
    let result = result_of(report);
    let expected = "3 requests are missing in the event log";
    assert_eq!(result.incomplete.as_deref(), Some(expected));
    assert!(!result.judge(&[]).passed);
}

/// Every criterion is about the value that it names.
#[test]
fn criteria_are_compared_with_the_values_of_the_result() {
    let _sim = Sim::start();
    let mut report = snapshot(0);
    report.latency_histogram.record_n(20_000_000, 90).unwrap();
    report
        .service_time_histogram
        .record_n(10_000_000, 90)
        .unwrap();
    report.counts = Counts {
        requests: 97,
        errors: 7,
        timeouts: 4,
        unanswered: 5,
        in_flight_drops: 11,
        generator_errors: 2,
        ..Default::default()
    };
    report.abandoned_requests = 1;
    let criteria: Vec<Criterion> = [
        "latency-p50 < 1",
        "service-time-p50 < 1",
        "requests < 1",
        "successful-requests < 1",
        "failed-requests < 1",
        "timeouts < 1",
        "dropped-requests < 1",
        "abandoned-requests < 1",
        "generator-errors < 1",
        "error-rate < 1",
        "latency-p95 < 1",
    ]
    .map(|text| text.parse().unwrap())
    .into();
    let mut result = result_of(report);
    result.saturation.backpressure_drops = 5;
    let verdict = result.judge(&criteria);
    let actual: Vec<_> = verdict.criteria[1..].iter().map(|c| c.actual).collect();
    let near = |actual: Option<f64>, expected: f64| (actual.unwrap() - expected).abs() < 0.1;
    assert!(near(actual[0], 20.0) && near(actual[1], 10.0), "{actual:?}");
    let counts = [97.0, 90.0, 26.0, 4.0, 11.0, 1.0, 2.0].map(Some);
    assert_eq!(actual[2..9], counts);
    assert_eq!(actual[9], Some(2600.0 / 116.0));
    assert_eq!(actual[10], None, "more than 5% have no answer");
}

/// Without them, the latencies look better the more requests get no answer.
#[test]
fn the_result_says_how_many_requests_the_latencies_do_not_include() {
    let _sim = Sim::start();
    let mut report = snapshot(1000);
    assert_eq!(result_of(report.clone()).unanswered, 0);
    report.counts.errors = 40;
    report.counts.client_errors = 30;
    report.counts.unanswered = 25;
    report.counts.in_flight_drops = 3;
    report.abandoned_requests = 2;
    assert_eq!(result_of(report).unanswered, 30);
}

#[test]
fn the_in_flight_limit_is_told_apart_from_other_signs_of_a_slow_server() {
    let _sim = Sim::start();
    let mut withheld = snapshot(1000);
    withheld.counts.in_flight_drops = 180;
    let result = result_of(withheld.clone());
    assert!(result.saturation.only_in_flight_limit());

    withheld.abandoned_requests = 500;
    withheld.in_flight_count = 500;
    let info = result_of(withheld).saturation;
    assert!(!info.only_in_flight_limit());
    assert!(info.server_signals.contains(&ServerSignal::Unfinished));
}

/// One of two workers takes none of its requests, or both take only half.
#[test]
fn a_worker_is_named_only_if_it_is_worse_than_the_others() {
    let _sim = Sim::start();
    let result_with = |drops: [u64; 2]| {
        let stats = TimerStats::new(2);
        let mut coordinator = Coordinator::new(
            Box::new(JumpingRate(100.0)),
            [None, Some(12)].map(worker_without_thread).into(),
            TimerThreadHandle {
                command_tx: flume::unbounded().0,
                thread: None,
                stats: stats.clone(),
            },
            {
                let (events_tx, events_rx) = flume::unbounded();
                for _ in 0..3 {
                    events_tx.send(exit(None)).unwrap();
                }
                events_rx
            },
            now(),
            ms(10),
            ms(200),
        );
        let windows = Rc::new(RefCell::new(Vec::new()));
        let seen = windows.clone();
        coordinator.on_progress(move |update| {
            let worst = update.saturation.describe_workers_behind();
            seen.borrow_mut().extend(worst);
        });
        for (worker, dropped) in drops.into_iter().enumerate() {
            stats.count_dispatched(worker, 1000 - dropped, now());
            stats.count_drops(worker, dropped, now());
        }
        let result = coordinator.run().unwrap();
        let info = result.saturation;
        assert_eq!(info.backpressure_drops, drops[0] + drops[1]);
        let windows = windows.borrow().clone();
        let worst = info.describe_workers_behind();
        (worst, info.only_some_workers_behind, windows)
    };
    let expected = "worker 1 (CPU 12) dropped 900 of its 1000 requests (90.0%)";
    let (worst, only_some, windows) = result_with([0, 900]);
    assert_eq!((worst.as_deref(), only_some), (Some(expected), true));
    assert_eq!(windows, [expected]);

    // It is worse, but the other one does not keep up either.
    let (worst, only_some, _) = result_with([330, 890]);
    assert!(worst.unwrap().starts_with("worker 1 ") && !only_some);

    let (worst, only_some, windows) = result_with([450, 450]);
    assert_eq!((worst, only_some, windows), (None, false, vec![]));
}

fn worker_without_thread(cpu: Option<usize>) -> IoWorkerHandle {
    IoWorkerHandle {
        metrics_rx: flume::unbounded().1,
        counts_rx: flume::unbounded().1,
        recycle_tx: flume::unbounded().0,
        control_tx: flume::unbounded().0,
        thread: None,
        core_id: 0,
        cpu: cpu.map(netanvil_topology::CpuId),
    }
}

// --- On the real clock: what the machine does. ---

/// Outside of a simulation the coordinator sleeps for real, and what another
/// thread sends ends a wait of any length.
#[test]
fn a_real_coordinator_is_woken_by_other_threads() {
    let long = Duration::from_secs(30);
    let mut fake = fake(long);
    fake.coordinator.set_drain_timeout(long);
    let (tx, rx) = flume::unbounded();
    fake.coordinator.set_external_commands(rx);
    let (draining_tx, draining_rx) = flume::bounded(1);
    fake.coordinator
        .on_drain(move || draining_tx.send(()).unwrap());
    let events_tx = fake.events_tx.clone();
    let start = Instant::now();
    let others = std::thread::spawn(move || {
        std::thread::sleep(ms(20));
        tx.send(WorkerCommand::Stop).unwrap();
        // Now it waits for its threads.
        draining_rx.recv().unwrap();
        std::thread::sleep(ms(20));
        for _ in 0..2 {
            events_tx.send(exit(None)).unwrap();
        }
    });
    let result = fake.coordinator.run().unwrap();
    others.join().unwrap();
    assert!(result.duration >= ms(20), "{:?}", result.duration);
    let took = start.elapsed();
    assert!(ms(40) <= took && took < long / 2, "{took:?}");
}
