//! Tests of the coordinator against channels instead of real threads.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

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

fn fake(duration: Duration) -> Fake {
    fake_with(duration, Duration::from_millis(200))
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
        Instant::now(),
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
            bytes_received: 0,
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
    warmup.last_start = Some(Instant::now() + Duration::from_secs(1));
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

/// Snapshots are merged in the ticks, which can be far apart.
#[test]
fn limits_wait_neither_for_a_snapshot_nor_for_a_tick() {
    let planned = Duration::from_secs(20);
    let mut fake = fake_with(planned, planned);
    fake.coordinator.set_limits(Limits {
        requests: Some(10),
        ..Default::default()
    });
    let counted = |requests| Counts {
        requests,
        ..Default::default()
    };
    let counts_tx = fake.counts_tx.clone();
    let metrics_tx = fake.metrics_tx.clone();
    let start = Instant::now();
    let worker = std::thread::spawn(move || {
        // Each includes the one before: 4 and 9 are not 13. There are checks in
        // between.
        for requests in [4, 9] {
            std::thread::sleep(Duration::from_millis(250));
            counts_tx.send(counted(requests)).unwrap();
        }
        std::thread::sleep(Duration::from_millis(250));
        let reached = start.elapsed();
        counts_tx.send(counted(10)).unwrap();
        metrics_tx.send(snapshot(10)).unwrap();
        reached
    });
    fake.thread_exits(None);
    fake.thread_exits(None);
    let result = fake.coordinator.run().unwrap();
    let took = start.elapsed();
    let reached = worker.join().unwrap();
    assert!(
        (reached..planned / 2).contains(&took),
        "{reached:?}, {took:?}"
    );
    assert_eq!(result.total_requests, 10);
}

/// A command wakes the coordinator between two checks. If the next ones were
/// counted from then, they would come just before the workers report instead of
/// after. A busy machine can delay a check, but not each time.
#[test]
fn commands_do_not_move_the_checks_of_limits() {
    let ms = Duration::from_millis;
    let took = |_| {
        let mut fake = fake(ms(3000));
        fake.coordinator.set_limits(Limits {
            requests: Some(10),
            ..Default::default()
        });
        let (tx, rx) = flume::unbounded();
        fake.coordinator.set_external_commands(rx);
        let counts_tx = fake.counts_tx.clone();
        fake.thread_exits(None);
        fake.thread_exits(None);
        let start = Instant::now();
        // The ticks are at 200 and 400 ms.
        let at = move |time| std::thread::sleep((start + time) - Instant::now());
        let worker = std::thread::spawn(move || {
            at(ms(250));
            tx.send(WorkerCommand::UpdateMetadata(vec![])).unwrap();
            at(ms(290));
            let requests = 10;
            counts_tx
                .send(Counts {
                    requests,
                    ..Default::default()
                })
                .unwrap();
            tx
        });
        fake.coordinator.run().unwrap();
        let took = start.elapsed();
        drop(worker.join());
        took
    };
    let fastest = (0..5).map(took).min().unwrap();
    assert!(fastest < ms(340), "{fastest:?}");
}

/// The wait for answers can be long, and what was sent is known before.
#[test]
fn progress_is_complete_while_a_test_that_reached_a_limit_waits() {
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
    let (metrics_tx, events_tx) = (fake.metrics_tx.clone(), fake.events_tx.clone());
    let (draining_tx, draining_rx) = flume::bounded(1);
    fake.coordinator
        .on_drain(move || draining_tx.send(()).unwrap());
    let progress = fake.progress.clone();
    let seen_at = Rc::new(RefCell::new(None));
    let first_seen = seen_at.clone();
    fake.coordinator.on_progress(move |update| {
        if update.counts.errors == errors {
            first_seen.borrow_mut().get_or_insert_with(Instant::now);
        }
        progress.borrow_mut().push(update.clone());
    });
    let threads = std::thread::spawn(move || {
        draining_rx.recv().unwrap();
        metrics_tx.send(last).unwrap();
        std::thread::sleep(Duration::from_millis(600));
        let ended = Instant::now();
        for _ in 0..2 {
            let exit = ThreadExit {
                thread: "fake".into(),
                error: None,
            };
            events_tx.send(ThreadEvent::Exited(exit)).unwrap();
        }
        ended
    });
    let result = fake.coordinator.run().unwrap();
    let ended = threads.join().unwrap();
    let progress = fake.progress.borrow();
    let shown = progress.last().unwrap();
    assert_eq!(shown.counts.errors, errors, "{shown:?}");
    assert!(seen_at.borrow().unwrap() < ended);
    let signals = &shown.saturation.server_signals;
    assert_eq!(*signals, [ServerSignal::Errors], "{shown:?}");
    assert_eq!(result.total_errors, errors);
}

/// Whatever arrives in or after which tick.
#[test]
fn every_snapshot_is_in_the_total_once() {
    let mut fake = fake(Duration::from_millis(100));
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
    let begin = Instant::now();
    let mut fake = fake(Duration::from_millis(10));
    let warmup_length = Duration::from_millis(5);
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
    let mut fake = fake(Duration::from_millis(10));
    fake.metrics_tx.send(snapshot(5)).unwrap();
    fake.timer_stats.count_dispatched(0, 14, Instant::now());
    fake.thread_exits(None);
    fake.thread_exits(None);
    let result = fake.coordinator.run().unwrap();
    assert_eq!((result.total_requests, result.abandoned_requests), (5, 9));
}

/// A stop can come during the warmup or soon after it, when some of those are
/// still unanswered.
#[test]
fn requests_of_the_warmup_are_not_abandoned() {
    let start = Instant::now();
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
    let duration = Duration::from_millis(1000);
    let mut fake = fake_with(duration, duration);
    fake.coordinator.warmup_duration(Duration::from_millis(900));
    let mut report = snapshot(1);
    report.counts.bytes_sent = 125_000;
    report.counts.bytes_received = 250_000;
    fake.metrics_tx.send(report).unwrap();
    fake.thread_exits(None);
    fake.thread_exits(None);
    fake.coordinator.run().unwrap();
    let progress = fake.progress.borrow();
    let update = progress.last().unwrap();
    let warmup = update.elapsed - update.measured;
    assert_eq!(warmup, Duration::from_millis(900));
    let (sent, received) = update.throughput_mbps();
    let expected = 1.0 / update.measured.as_secs_f64();
    assert!((sent / expected - 1.0).abs() < 1e-9, "{sent}, {expected}");
    assert_eq!(received, 2.0 * sent);
    let line = netanvil_core::ProgressLine::new(update).to_string();
    let shown = format!("{sent:.1} Mbps send");
    assert!(line.contains(&shown), "{line}, {shown}");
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
    assert!(matches!(message, Ok(WorkerControl::AbandonLate)));
}

#[test]
fn the_end_of_the_load_elsewhere_cuts_nothing_off() {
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
    let mut fake = fake(Duration::from_millis(200));
    fake.timer_stats.count_dispatched(0, 20, Instant::now());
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
    let mut fake = fake(Duration::from_millis(200));
    let due = Rc::new(RefCell::new(Vec::new()));
    fake.coordinator.watch_workers(Box::new(Due(due.clone())));
    let (commands, received) = flume::unbounded();
    fake.coordinator.set_external_commands(received);
    fake.metrics_tx.send(snapshot(1)).unwrap();
    std::thread::sleep(Duration::from_millis(5));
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
    let start = Instant::now();
    let mut fake = fake(Duration::from_millis(500));
    let warmup = Duration::from_millis(400);
    fake.coordinator.warmup_duration(warmup);
    let measured = start + warmup + Duration::from_millis(50);
    // Before the coordinator could notice the end of the warmup.
    fake.timer_stats.count_drops(0, 3, measured);
    let stats = fake.timer_stats.clone();
    let later = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(450));
        stats.count_drops(0, 7, start);
    });
    fake.thread_exits(None);
    fake.thread_exits(None);
    let result = fake.coordinator.run().unwrap();
    later.join().unwrap();
    assert_eq!(fake.timer_stats.total().dropped, 10);
    assert_eq!(result.saturation.backpressure_drops, 3);
}

/// A backlog that is sent after the end belongs to the test. The usual delay of
/// a request does not make a test longer, or no rate would ever be reached.
#[test]
fn the_time_of_a_test_includes_requests_that_were_sent_late() {
    let planned = Duration::from_millis(100);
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
    let before = Instant::now();
    let mut on_time = fake(planned);
    let last = before + planned + Duration::from_micros(50);
    assert_eq!(duration_with(last, &mut on_time), planned);

    let mut late = fake(planned);
    let delay = Duration::from_millis(150);
    let duration = duration_with(Instant::now() + delay, &mut late);
    assert!((delay..2 * delay).contains(&duration), "{duration:?}");
}

/// Even if the coordinator wakes up late for the start.
#[test]
fn drops_right_after_the_start_are_in_the_result() {
    let mut fake = fake(Duration::from_millis(100));
    fake.coordinator.warmup_duration(Duration::ZERO);
    fake.timer_stats.count_drops(0, 3, Instant::now());
    fake.thread_exits(None);
    fake.thread_exits(None);
    let result = fake.coordinator.run().unwrap();
    assert_eq!(result.saturation.backpressure_drops, 3);
}

#[test]
fn a_test_stopped_during_the_warmup_has_no_drops() {
    let mut fake = fake(Duration::from_secs(3600));
    fake.coordinator.warmup_duration(Duration::from_secs(1800));
    fake.timer_stats.count_drops(0, 7, Instant::now());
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
    let before = Instant::now();
    let mut fake = fake(Duration::from_secs(3600));
    let (tx, rx) = flume::unbounded();
    fake.coordinator.set_external_commands(rx);
    // Something that takes long, after the timer has been told to stop.
    fake.coordinator
        .on_progress(|_| std::thread::sleep(Duration::from_millis(300)));
    fake.metrics_tx.send(snapshot(5)).unwrap();
    tx.send(WorkerCommand::Stop).unwrap();
    fake.thread_exits(None);
    fake.thread_exits(None);
    let result = fake.coordinator.run().unwrap();
    let stops: Vec<_> = fake
        .command_rx
        .drain()
        .filter_map(|command| match command {
            TimerCommand::Stop { at } => Some(at),
            _ => None,
        })
        .collect();
    assert!(!stops.is_empty());
    for at in stops {
        assert!(result.duration <= at - before, "{:?}", result.duration);
    }
}

#[test]
fn a_test_that_was_stopped_does_not_pass() {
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
    let json = serde_json::to_value(&result).unwrap();
    assert!(json["error"].as_str().unwrap().contains("stopped"));
}

fn result_of(report: MetricsSnapshot) -> netanvil_core::TestResult {
    let mut fake = fake(Duration::from_millis(10));
    fake.metrics_tx.send(report).unwrap();
    fake.thread_exits(None);
    fake.thread_exits(None);
    fake.coordinator.run().unwrap()
}

#[test]
fn warnings_about_the_rate_are_notes_of_the_verdict() {
    let verdict = result_of(snapshot(5)).judge(&[]);
    assert!(verdict.passed);
    assert_eq!(verdict.notes, ["a signal was missing"]);
}

#[test]
fn a_test_with_an_incomplete_event_log_does_not_pass() {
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

/// The summary after a test in which `report` was all a worker had to say.
fn summary_of(report: MetricsSnapshot) -> String {
    netanvil_core::Report::new(&result_of(report)).to_string()
}

/// Without them, the latencies look better the more requests get no answer.
#[test]
fn the_summary_says_how_many_requests_the_latencies_do_not_include() {
    let mut report = snapshot(1000);
    let not_included = |summary: &str| -> Vec<u64> {
        let lines = summary
            .lines()
            .filter(|line| line.contains("not included:"));
        lines
            .map(|line| line.split_whitespace().nth(2).unwrap().parse().unwrap())
            .collect()
    };
    assert_eq!(not_included(&summary_of(report.clone())), [0; 0]);
    report.counts.errors = 40;
    report.counts.client_errors = 30;
    report.counts.unanswered = 25;
    report.counts.in_flight_drops = 3;
    report.abandoned_requests = 2;
    let summary = summary_of(report.clone());
    // Neither do the service times.
    assert_eq!(not_included(&summary), [30, 30], "{summary}");
    let json = serde_json::to_value(result_of(report)).unwrap();
    assert_eq!(json["unanswered"], 30, "{json}");
}

#[test]
fn the_summary_does_not_blame_the_server_for_the_in_flight_limit_alone() {
    let mut withheld = snapshot(1000);
    withheld.counts.in_flight_drops = 180;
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

/// One of two workers takes none of its requests, or both take only half.
#[test]
fn the_summary_names_a_worker_only_if_it_is_worse_than_the_others() {
    let summary_with = |drops: [u64; 2]| {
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
                    let exit = ThreadExit {
                        thread: "fake".into(),
                        error: None,
                    };
                    events_tx.send(ThreadEvent::Exited(exit)).unwrap();
                }
                events_rx
            },
            Instant::now(),
            Duration::from_millis(10),
            Duration::from_millis(200),
        );
        let lines = Rc::new(RefCell::new(Vec::new()));
        let seen = lines.clone();
        coordinator.on_progress(move |update| {
            let line = netanvil_core::ProgressLine::new(update).to_string();
            seen.borrow_mut().push(line);
        });
        for (worker, dropped) in drops.into_iter().enumerate() {
            stats.count_dispatched(worker, 1000 - dropped, Instant::now());
            stats.count_drops(worker, dropped, Instant::now());
        }
        let result = coordinator.run().unwrap();
        let line = lines.borrow().join("");
        assert_eq!(result.saturation.backpressure_drops, drops[0] + drops[1]);
        (netanvil_core::Report::new(&result).to_string(), line)
    };
    let expected = "worker 1 (CPU 12) dropped 900 of its 1000 requests (90.0%)";
    let (summary, line) = summary_with([0, 900]);
    assert!(
        summary.contains(&format!("Behind others: {expected}\n")),
        "{summary}"
    );
    assert!(
        summary.contains("check what else runs on their CPUs"),
        "{summary}"
    );
    assert!(!summary.contains("add more cores"), "{summary}");
    assert!(line.ends_with(&format!("[{expected}]")), "{line}");

    // It is worse, but the other one does not keep up either.
    let (summary, _) = summary_with([330, 890]);
    assert!(summary.contains("Behind others: worker 1"), "{summary}");
    assert!(summary.contains("add more cores"), "{summary}");
    assert!(!summary.contains("check what else runs"), "{summary}");

    let (summary, line) = summary_with([450, 450]);
    assert!(!summary.contains("Behind others"), "{summary}");
    assert!(summary.contains("add more cores"), "{summary}");
    assert!(!line.contains("worker"), "{line}");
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
