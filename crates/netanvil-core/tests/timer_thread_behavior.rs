//! Behavioral tests for the timer thread.
//!
//! These tests validate the timer thread in isolation: correct dispatch rate,
//! command forwarding, backpressure detection, and multi-worker distribution.

use std::time::{Duration, Instant};

use netanvil_core::timer_thread::{
    self, TimerStats, WorkerLink, FIRE_CHANNEL_CAPACITY, HANDOUT_LEAD,
};
use netanvil_core::Breaks;
use netanvil_core::ConstantRateScheduler;
use netanvil_core::PoissonScheduler;
use netanvil_core::{ScheduledRequest, SendPermit, TimerCommand, WorkerControl};
use netanvil_types::RequestScheduler;

struct TestTimer {
    cmd_tx: flume::Sender<TimerCommand>,
    fire_rxs: Vec<flume::Receiver<ScheduledRequest>>,
    control_rxs: Vec<flume::Receiver<WorkerControl>>,
    stats: TimerStats,
    thread: std::thread::JoinHandle<()>,
}

fn rate_now(rps: f64) -> TimerCommand {
    let at = Instant::now();
    TimerCommand::UpdateRate { rps, at }
}

fn stop_now() -> TimerCommand {
    TimerCommand::Stop { at: Instant::now() }
}

/// Run the timer loop in a background thread, with one worker per scheduler.
fn spawn_timer(schedulers: Vec<Box<dyn RequestScheduler>>, channel_capacity: usize) -> TestTimer {
    let mut links = Vec::new();
    let mut fire_rxs = Vec::new();
    let mut control_rxs = Vec::new();
    for _ in &schedulers {
        let (fire_tx, fire_rx) = flume::bounded(channel_capacity);
        let (control_tx, control_rx) = flume::unbounded();
        links.push(WorkerLink {
            fire_tx,
            control_tx,
        });
        fire_rxs.push(fire_rx);
        control_rxs.push(control_rx);
    }
    let (cmd_tx, cmd_rx) = flume::unbounded();
    let stats = TimerStats::new(links.len());
    let thread_stats = stats.clone();
    let thread = std::thread::Builder::new()
        .name("test-timer".into())
        .spawn(move || timer_thread::timer_loop(schedulers, links, cmd_rx, thread_stats))
        .unwrap();
    TestTimer {
        cmd_tx,
        fire_rxs,
        control_rxs,
        stats,
        thread,
    }
}

#[test]
fn timer_dispatches_at_correct_rate() {
    // 1 worker, 1000 RPS for 1 second → ~1000 Fire messages.
    let start = Instant::now();
    let schedulers: Vec<Box<dyn RequestScheduler>> = vec![Box::new(ConstantRateScheduler::new(
        1000.0,
        start,
        Some(Duration::from_secs(1)),
    ))];

    let TestTimer {
        cmd_tx: _cmd_tx,
        fire_rxs,
        thread,
        ..
    } = spawn_timer(schedulers, FIRE_CHANNEL_CAPACITY);

    thread.join().unwrap();

    let mut count = 0u64;
    while fire_rxs[0].try_recv().is_ok() {
        count += 1;
    }

    // Allow 10% tolerance
    let expected = 1000u64;
    let lower = (expected as f64 * 0.90) as u64;
    let upper = (expected as f64 * 1.10) as u64;
    assert!(
        count >= lower && count <= upper,
        "expected ~{expected} fire events, got {count} (bounds: {lower}..{upper})"
    );
}

#[test]
fn timer_dispatches_at_high_rate() {
    // 1 worker, 5K RPS for 500ms → ~2500 Fire messages.
    // A drain thread reads from the channel to prevent backpressure.
    let start = Instant::now();
    let schedulers: Vec<Box<dyn RequestScheduler>> = vec![Box::new(ConstantRateScheduler::new(
        5_000.0,
        start,
        Some(Duration::from_millis(500)),
    ))];

    let TestTimer {
        cmd_tx: _cmd_tx,
        fire_rxs,
        thread,
        ..
    } = spawn_timer(schedulers, FIRE_CHANNEL_CAPACITY);

    // Drain the channel in a background thread to prevent backpressure stalls
    let rx = fire_rxs.into_iter().next().unwrap();
    let drain_handle = std::thread::spawn(move || {
        let mut count = 0u64;
        while rx.recv_timeout(Duration::from_secs(5)).is_ok() {
            count += 1;
        }
        count
    });

    thread.join().unwrap();
    let count = drain_handle.join().unwrap();

    let expected = 2500u64;
    let lower = (expected as f64 * 0.85) as u64;
    let upper = (expected as f64 * 1.15) as u64;
    assert!(
        count >= lower && count <= upper,
        "expected ~{expected} fire events at 5K RPS for 500ms, got {count}"
    );
}

#[test]
fn timer_rate_update_propagates_to_schedulers() {
    // Start at 100 RPS, after 500ms update to 400 RPS, run for 1s total.
    // Expected: ~50 (first 500ms at 100) + ~200 (last 500ms at 400) = ~250
    let start = Instant::now();
    let schedulers: Vec<Box<dyn RequestScheduler>> = vec![Box::new(ConstantRateScheduler::new(
        100.0,
        start,
        Some(Duration::from_secs(1)),
    ))];

    let TestTimer {
        cmd_tx,
        fire_rxs,
        thread,
        ..
    } = spawn_timer(schedulers, FIRE_CHANNEL_CAPACITY);

    // Send rate update after 500ms
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        let _ = cmd_tx.send(rate_now(400.0));
    });

    thread.join().unwrap();

    let mut count = 0u64;
    while fire_rxs[0].try_recv().is_ok() {
        count += 1;
    }

    // ~50 + ~200 = ~250, allow generous tolerance
    assert!(
        count > 150,
        "expected ~250 with rate change from 100→400, got {count}"
    );
    assert!(
        count < 400,
        "too many requests with rate change, got {count}"
    );
}

#[test]
fn timer_target_update_forwarded_to_all_workers() {
    // 4 workers — send UpdateTargets, verify all workers receive it.
    let start = Instant::now();
    let mut schedulers: Vec<Box<dyn RequestScheduler>> = Vec::new();
    for _ in 0..4 {
        schedulers.push(Box::new(ConstantRateScheduler::new(
            10.0,
            start,
            Some(Duration::from_secs(1)),
        )));
    }

    let TestTimer {
        cmd_tx,
        fire_rxs: _fire_rxs,
        control_rxs,
        thread,
        ..
    } = spawn_timer(schedulers, FIRE_CHANNEL_CAPACITY);

    // Send target update, then stop
    std::thread::sleep(Duration::from_millis(100));
    cmd_tx
        .send(TimerCommand::UpdateTargets(
            vec!["http://new.test/".to_string()].into(),
        ))
        .unwrap();
    std::thread::sleep(Duration::from_millis(100));
    cmd_tx.send(stop_now()).unwrap();

    thread.join().unwrap();

    // Each worker should have received the UpdateTargets message
    for (i, rx) in control_rxs.iter().enumerate() {
        let mut found_update = false;
        while let Ok(msg) = rx.try_recv() {
            if matches!(msg, WorkerControl::UpdateTargets(_)) {
                found_update = true;
            }
        }
        assert!(
            found_update,
            "worker {i} did not receive UpdateTargets message"
        );
    }
}

#[test]
fn timer_header_update_forwarded_to_all_workers() {
    // 2 workers — send UpdateMetadata, verify both receive it.
    let start = Instant::now();
    let schedulers: Vec<Box<dyn RequestScheduler>> = vec![
        Box::new(ConstantRateScheduler::new(
            10.0,
            start,
            Some(Duration::from_secs(1)),
        )),
        Box::new(ConstantRateScheduler::new(
            10.0,
            start,
            Some(Duration::from_secs(1)),
        )),
    ];

    let TestTimer {
        cmd_tx,
        fire_rxs: _fire_rxs,
        control_rxs,
        thread,
        ..
    } = spawn_timer(schedulers, FIRE_CHANNEL_CAPACITY);

    std::thread::sleep(Duration::from_millis(100));
    cmd_tx
        .send(TimerCommand::UpdateMetadata(vec![(
            "X-Test".into(),
            "value".into(),
        )]))
        .unwrap();
    std::thread::sleep(Duration::from_millis(100));
    cmd_tx.send(stop_now()).unwrap();

    thread.join().unwrap();

    for (i, rx) in control_rxs.iter().enumerate() {
        let mut found_update = false;
        while let Ok(msg) = rx.try_recv() {
            if matches!(msg, WorkerControl::UpdateMetadata(_)) {
                found_update = true;
            }
        }
        assert!(
            found_update,
            "worker {i} did not receive UpdateMetadata message"
        );
    }
}

#[test]
fn timer_stop_terminates_thread_and_notifies_workers() {
    // Send Stop, verify thread exits and all workers get Stop.
    let start = Instant::now();
    let schedulers: Vec<Box<dyn RequestScheduler>> = vec![
        Box::new(ConstantRateScheduler::new(
            100.0,
            start,
            Some(Duration::from_secs(60)), // long duration — Stop should pre-empt
        )),
        Box::new(ConstantRateScheduler::new(
            100.0,
            start,
            Some(Duration::from_secs(60)),
        )),
    ];

    let TestTimer {
        cmd_tx,
        fire_rxs: _fire_rxs,
        control_rxs,
        thread,
        ..
    } = spawn_timer(schedulers, FIRE_CHANNEL_CAPACITY);

    std::thread::sleep(Duration::from_millis(200));
    cmd_tx.send(stop_now()).unwrap();

    let before = Instant::now();
    thread.join().unwrap();
    let join_elapsed = before.elapsed();

    assert!(
        join_elapsed < Duration::from_secs(2),
        "timer thread should exit promptly after Stop, took {:?}",
        join_elapsed
    );

    // Both workers should have received Stop
    for (i, rx) in control_rxs.iter().enumerate() {
        let mut found_stop = false;
        while let Ok(msg) = rx.try_recv() {
            if matches!(msg, WorkerControl::Stop { .. }) {
                found_stop = true;
            }
        }
        assert!(
            found_stop,
            "worker {i} did not receive Stop message from timer"
        );
    }
}

#[test]
fn timer_backpressure_detection() {
    // Use a tiny channel capacity, moderate rate → timer should experience
    // backpressure (try_send failures) and continue without blocking.
    let start = Instant::now();
    let schedulers: Vec<Box<dyn RequestScheduler>> = vec![Box::new(ConstantRateScheduler::new(
        500.0,
        start,
        Some(Duration::from_millis(200)),
    ))];

    // Channel capacity of 2: guaranteed to overflow at 500 RPS
    let TestTimer {
        cmd_tx,
        fire_rxs,
        thread,
        ..
    } = spawn_timer(schedulers, 2);

    // Don't drain the receiver — let it fill up
    thread.join().unwrap();

    // The timer should have completed without blocking.
    // Count received messages — should be far fewer than expected 100
    // because the channel was full most of the time.
    let mut count = 0u64;
    while fire_rxs[0].try_recv().is_ok() {
        count += 1;
    }

    // With capacity 2, we should have received very few messages
    // (only what fit). The key assertion is that the timer
    // thread completed — it didn't deadlock.
    assert!(
        count < 50,
        "with channel capacity 2, most messages should be dropped, got {count}"
    );

    drop(cmd_tx); // keep cmd_tx alive so the command channel doesn't disconnect early
}

#[test]
fn timer_round_robin_distribution() {
    // 4 workers at equal rate — each should get approximately 25% of messages.
    let start = Instant::now();
    let mut schedulers: Vec<Box<dyn RequestScheduler>> = Vec::new();
    for _ in 0..4 {
        schedulers.push(Box::new(ConstantRateScheduler::new(
            250.0, // 250 RPS per scheduler = 1000 total
            start,
            Some(Duration::from_secs(1)),
        )));
    }

    let TestTimer {
        cmd_tx: _cmd_tx,
        fire_rxs,
        thread,
        ..
    } = spawn_timer(schedulers, FIRE_CHANNEL_CAPACITY);

    thread.join().unwrap();

    let mut counts = [0u64; 4];
    for (i, rx) in fire_rxs.iter().enumerate() {
        while rx.try_recv().is_ok() {
            counts[i] += 1;
        }
    }

    let total: u64 = counts.iter().sum();
    assert!(
        total > 800 && total < 1200,
        "total should be ~1000, got {total}"
    );

    // Each worker should have ~250 requests (25%)
    for (i, &count) in counts.iter().enumerate() {
        let expected = total as f64 / 4.0;
        let lower = (expected * 0.60) as u64;
        let upper = (expected * 1.40) as u64;
        assert!(
            count >= lower && count <= upper,
            "worker {i} got {count} requests, expected ~{expected:.0} (bounds: {lower}..{upper})"
        );
    }
}

#[test]
fn timer_precision_intended_times_are_accurate() {
    // Verify that the intended_time in Fire messages matches what the
    // scheduler would produce (monotonically increasing, correctly spaced).
    let start = Instant::now();
    let schedulers: Vec<Box<dyn RequestScheduler>> = vec![Box::new(ConstantRateScheduler::new(
        100.0,
        start,
        Some(Duration::from_millis(500)),
    ))];

    let TestTimer {
        cmd_tx: _cmd_tx,
        fire_rxs,
        thread,
        ..
    } = spawn_timer(schedulers, FIRE_CHANNEL_CAPACITY);

    thread.join().unwrap();

    let mut times = Vec::new();
    while let Ok(request) = fire_rxs[0].try_recv() {
        times.push(request.intended_time);
    }

    assert!(
        times.len() >= 40,
        "expected ~50 events in 500ms at 100 RPS, got {}",
        times.len()
    );

    // Check monotonicity
    for window in times.windows(2) {
        assert!(
            window[1] >= window[0],
            "intended times must be monotonically increasing"
        );
    }

    // Check spacing is approximately 10ms (1/100 RPS)
    let intervals: Vec<Duration> = times.windows(2).map(|w| w[1] - w[0]).collect();
    let avg_interval = intervals.iter().sum::<Duration>() / intervals.len() as u32;
    let expected_interval = Duration::from_millis(10);

    // Allow 20% tolerance on average interval
    let lower = expected_interval.mul_f64(0.80);
    let upper = expected_interval.mul_f64(1.20);
    assert!(
        avg_interval >= lower && avg_interval <= upper,
        "average interval should be ~{expected_interval:?}, got {avg_interval:?}"
    );
}

#[test]
fn timer_with_poisson_scheduler_produces_correct_count() {
    // Verify timer thread works with Poisson scheduler (exponential inter-arrivals).
    let start = Instant::now();
    let schedulers: Vec<Box<dyn RequestScheduler>> = vec![Box::new(PoissonScheduler::with_seed(
        500.0,
        start,
        Some(Duration::from_secs(1)),
        42,
    ))];

    let TestTimer {
        cmd_tx: _cmd_tx,
        fire_rxs,
        thread,
        ..
    } = spawn_timer(schedulers, FIRE_CHANNEL_CAPACITY);

    thread.join().unwrap();

    let mut count = 0u64;
    while fire_rxs[0].try_recv().is_ok() {
        count += 1;
    }

    // Poisson with mean 500 for 1 second → ~500 events, allow 20% tolerance
    let expected = 500u64;
    let lower = (expected as f64 * 0.80) as u64;
    let upper = (expected as f64 * 1.20) as u64;
    assert!(
        count >= lower && count <= upper,
        "expected ~{expected} Poisson events, got {count} (bounds: {lower}..{upper})"
    );
}

#[test]
fn timer_reacts_to_commands_between_distant_requests() {
    // One request per 1000 seconds: the timer spends all its time waiting.
    let schedulers: Vec<Box<dyn RequestScheduler>> = vec![Box::new(
        ConstantRateScheduler::with_phase(0.001, Instant::now(), None, 0.5),
    )];
    let timer = spawn_timer(schedulers, FIRE_CHANNEL_CAPACITY);
    let timeout = Duration::from_secs(5);

    let targets = vec!["http://new.test/".to_string()];
    timer
        .cmd_tx
        .send(TimerCommand::UpdateTargets(targets.into()))
        .unwrap();
    let message = timer.control_rxs[0].recv_timeout(timeout);
    assert!(matches!(message, Ok(WorkerControl::UpdateTargets(_))));

    // The pending request must not wait for the old schedule either.
    timer.cmd_tx.send(rate_now(1000.0)).unwrap();
    assert!(timer.fire_rxs[0].recv_timeout(timeout).is_ok());

    timer.cmd_tx.send(stop_now()).unwrap();
    let message = timer.control_rxs[0].recv_timeout(timeout);
    assert!(matches!(message, Ok(WorkerControl::Stop { .. })));
    timer.thread.join().unwrap();
}

#[test]
fn paused_timer_dispatches_nothing_until_resumed() {
    let schedulers: Vec<Box<dyn RequestScheduler>> = vec![Box::new(ConstantRateScheduler::new(
        0.0,
        Instant::now(),
        None,
    ))];
    let timer = spawn_timer(schedulers, FIRE_CHANNEL_CAPACITY);
    let paused = timer.fire_rxs[0].recv_timeout(Duration::from_millis(100));
    assert!(paused.is_err());

    timer.cmd_tx.send(rate_now(100.0)).unwrap();
    let resumed = timer.fire_rxs[0].recv_timeout(Duration::from_secs(5));
    assert!(resumed.is_ok());

    timer.cmd_tx.send(stop_now()).unwrap();
    timer.thread.join().unwrap();
}

#[test]
fn updates_do_not_block_on_a_worker_with_a_full_channel() {
    // The first worker never reads anything. The second must still be served.
    let schedulers: Vec<Box<dyn RequestScheduler>> = (0..2)
        .map(|_| Box::new(ConstantRateScheduler::new(1000.0, Instant::now(), None)) as Box<_>)
        .collect();
    let timer = spawn_timer(schedulers, 1);
    while timer.stats.total().dropped == 0 {
        std::thread::yield_now();
    }

    for _ in 0..100 {
        timer
            .cmd_tx
            .send(TimerCommand::UpdateTargets(vec![].into()))
            .unwrap();
    }
    timer.cmd_tx.send(stop_now()).unwrap();
    for rx in &timer.control_rxs {
        for _ in 0..100 {
            let message = rx.recv_timeout(Duration::from_secs(5));
            assert!(matches!(message, Ok(WorkerControl::UpdateTargets(_))));
        }
    }
    timer.thread.join().unwrap();
}

#[test]
fn a_disconnected_worker_does_not_stop_the_others() {
    let start = Instant::now();
    let schedulers: Vec<Box<dyn RequestScheduler>> = (0..2)
        .map(|_| {
            let duration = Some(Duration::from_millis(200));
            Box::new(ConstantRateScheduler::new(100.0, start, duration)) as Box<_>
        })
        .collect();
    let mut timer = spawn_timer(schedulers, FIRE_CHANNEL_CAPACITY);
    timer.fire_rxs.remove(0);
    timer.thread.join().unwrap();
    assert_eq!(timer.fire_rxs[0].drain().count(), 20);
}

/// Run the timer for one worker on this thread, with all commands already
/// waiting. Returns the dispatched requests and the number of drops.
fn run_overdue(
    rps: f64,
    overdue: Duration,
    commands: Vec<TimerCommand>,
    capacity: usize,
) -> (usize, u64) {
    let scheduler = ConstantRateScheduler::new(rps, Instant::now() - overdue, Some(overdue));
    run_scheduler(scheduler, commands, capacity)
}

fn run_scheduler(
    scheduler: ConstantRateScheduler,
    commands: Vec<TimerCommand>,
    capacity: usize,
) -> (usize, u64) {
    run_with_permit(scheduler, commands, capacity, None)
}

fn run_with_permit(
    scheduler: ConstantRateScheduler,
    commands: Vec<TimerCommand>,
    capacity: usize,
    permit: Option<SendPermit>,
) -> (usize, u64) {
    let (fire_tx, fire_rx) = flume::bounded(capacity);
    let (control_tx, _control_rx) = flume::unbounded();
    let (cmd_tx, cmd_rx) = flume::unbounded();
    for command in commands {
        cmd_tx.send(command).unwrap();
    }
    let stats = TimerStats::new(1);
    let link = WorkerLink {
        fire_tx,
        control_tx,
    };
    let schedulers: Vec<Box<dyn RequestScheduler>> = vec![Box::new(scheduler)];
    timer_thread::timer_loop_with_permit(
        schedulers,
        vec![link],
        cmd_rx,
        stats.clone(),
        permit,
        Breaks::none(),
    );
    let dropped = stats.total().dropped;
    (fire_rx.drain().count(), dropped)
}

#[test]
fn requests_overdue_at_the_stop_are_dispatched_or_counted() {
    let second = Duration::from_secs(1);
    let stop = || vec![stop_now()];
    assert_eq!(run_overdue(100.0, second, stop(), 1000), (100, 0));
    assert_eq!(run_overdue(100.0, second, stop(), 30), (30, 70));
}

#[test]
fn requests_overdue_at_an_abort_are_dropped() {
    let abort = vec![TimerCommand::Abort];
    let outcome = run_overdue(100.0, Duration::from_secs(1), abort, 1000);
    assert_eq!(outcome, (0, 100));
}

/// Workers get the abort directly, so they can be gone before the timer hears of it.
#[test]
fn requests_for_a_worker_that_has_ended_are_dropped() {
    let second = Duration::from_secs(1);
    let start = Instant::now() - second;
    let (fire_tx, fire_rx) = flume::bounded(1000);
    let (control_tx, _control_rx) = flume::unbounded();
    let (cmd_tx, cmd_rx) = flume::unbounded();
    drop(fire_rx);
    // The timer finds out while it catches up.
    cmd_tx.send(rate_now(50.0)).unwrap();
    cmd_tx.send(TimerCommand::Abort).unwrap();
    let scheduler = ConstantRateScheduler::new(100.0, start, Some(second));
    let stats = TimerStats::new(1);
    timer_thread::timer_loop(
        vec![Box::new(scheduler)],
        vec![WorkerLink {
            fire_tx,
            control_tx,
        }],
        cmd_rx,
        stats.clone(),
    );
    assert_eq!(stats.total().dropped, 100);
}

/// When requests are skipped all at once as well as when they are dropped one by
/// one, and with a limit for their number that is not reached.
#[test]
fn drops_are_counted_for_the_worker_that_they_were_meant_for() {
    let second = Duration::from_secs(1);
    let start = Instant::now() - second;
    for (command, dispatched) in [(stop_now(), [10, 0, 10]), (TimerCommand::Abort, [0; 3])] {
        let mut schedulers: Vec<Box<dyn RequestScheduler>> = Vec::new();
        let mut links = Vec::new();
        let mut fire_rxs = Vec::new();
        for rps in [30.0, 20.0, 10.0] {
            schedulers.push(Box::new(ConstantRateScheduler::new(
                rps,
                start,
                Some(second),
            )));
            let (fire_tx, fire_rx) = flume::bounded(10);
            links.push(WorkerLink {
                fire_tx,
                control_tx: flume::unbounded().0,
            });
            fire_rxs.push(fire_rx);
        }
        // This worker has ended.
        fire_rxs.remove(1);
        let (cmd_tx, cmd_rx) = flume::unbounded();
        cmd_tx.send(command).unwrap();
        let stats = TimerStats::new(3);
        let permit = SendPermit::unlimited();
        permit.allow_requests(1000);
        timer_thread::timer_loop_with_permit(
            schedulers,
            links,
            cmd_rx,
            stats.clone(),
            Some(permit),
            Breaks::none(),
        );
        let counts: Vec<_> = stats.per_worker().collect();
        assert_eq!(
            counts.iter().map(|c| c.due()).collect::<Vec<_>>(),
            [30, 20, 10]
        );
        let sent: Vec<_> = counts.iter().map(|c| c.dispatched).collect();
        assert_eq!(sent, dispatched);
    }
}

#[test]
fn pausing_does_not_forget_overdue_requests() {
    let commands = vec![rate_now(0.0), stop_now()];
    let outcome = run_overdue(100.0, Duration::from_secs(1), commands, 1000);
    assert_eq!(outcome, (100, 0));
}

/// As if the thread had not run until the test was over: it finds what the
/// coordinator has decided, but the schedule must be the same.
#[test]
fn a_late_timer_follows_the_rate_changes_at_their_times() {
    let ms = Duration::from_millis;
    let start = Instant::now() - ms(1000);
    let rate = |rps, after| TimerCommand::UpdateRate {
        rps,
        at: start + ms(after),
    };
    let commands = vec![
        rate(100.0, 0),
        rate(1000.0, 500),
        rate(0.0, 600),
        rate(100.0, 800),
        stop_now(),
    ];
    let total = 50 + 100 + 20;
    for capacity in [1000, 30] {
        let paused = ConstantRateScheduler::new(0.0, start, Some(ms(1000)));
        let (sent, dropped) = run_scheduler(paused, commands.clone(), capacity);
        assert_eq!(sent as u64 + dropped, total);
        // Unless the machine is very busy, all of it fits.
        assert!(sent <= capacity);
    }
}

/// Tell a timer that has sent 600 of 1000 requests in 0.6 of a second that the
/// rate changed at 0.5. Returns when the requests of each worker were due, in
/// seconds from the start.
fn told_too_late(rps: f64, workers: usize) -> Vec<Vec<f64>> {
    let ms = Duration::from_millis;
    let start = Instant::now() - ms(1000);
    let share = 1000.0 / workers as f64;
    let mut links = Vec::new();
    let mut requests = Vec::new();
    let mut schedulers: Vec<Box<dyn RequestScheduler>> = Vec::new();
    for worker in 0..workers {
        let phase = worker as f64 / workers as f64;
        let scheduler = ConstantRateScheduler::with_phase(share, start, Some(ms(4000)), phase);
        schedulers.push(Box::new(scheduler));
        let (fire_tx, fire_rx) = flume::unbounded();
        let (control_tx, _) = flume::unbounded();
        links.push(WorkerLink {
            fire_tx,
            control_tx,
        });
        requests.push(fire_rx);
    }
    let (cmd_tx, cmd_rx) = flume::unbounded();
    // This makes it send what was due before.
    for (rps, after) in [(1001.0, 600), (rps, 500)] {
        let at = start + ms(after);
        cmd_tx.send(TimerCommand::UpdateRate { rps, at }).unwrap();
    }
    drop(cmd_tx);
    let stats = TimerStats::new(links.len());
    timer_thread::timer_loop(schedulers, links, cmd_rx, stats);
    let due = |r: ScheduledRequest| (r.intended_time - start).as_secs_f64();
    requests
        .iter()
        .map(|rx| rx.drain().map(due).collect())
        .collect()
}

/// What was sent before the timer heard of a change is not made up for: after a
/// large cut, that would mean silence for a long time.
#[test]
fn a_rate_change_starts_after_what_was_sent_already() {
    for (rps, after) in [(1.0, 3), (100.0, 340), (2000.0, 6800)] {
        let due = &told_too_late(rps, 1)[0];
        let sent = due.len() as i64;
        assert!((sent - 600 - after).abs() <= 1, "{sent} at {rps}");
        let gaps = due.windows(2).map(|w| w[1] - w[0]);
        let longest = gaps.fold(0.0, f64::max);
        assert!(longest <= 1.001 / rps.min(1000.0), "{longest} s at {rps}");
        assert!(due.windows(2).all(|w| w[0] < w[1]));
    }
}

/// Only what has been handed out when the timer hears of a change has the old
/// rate, which is at most what is due in the next millisecond.
#[test]
fn the_old_rate_ends_with_what_was_handed_out() {
    let start = Instant::now();
    let scheduler = ConstantRateScheduler::new(1000.0, start, None);
    let (fire_tx, fire_rx) = flume::unbounded();
    let (control_tx, _control_rx) = flume::unbounded();
    let link = WorkerLink {
        fire_tx,
        control_tx,
    };
    let (cmd_tx, cmd_rx) = flume::unbounded();
    let commands = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        cmd_tx.send(rate_now(4000.0)).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        cmd_tx.send(stop_now()).unwrap();
    });
    timer_thread::timer_loop(
        vec![Box::new(scheduler)],
        vec![link],
        cmd_rx,
        TimerStats::new(1),
    );
    commands.join().unwrap();
    let sent: Vec<ScheduledRequest> = fire_rx.drain().collect();
    let gap = |pair: &[ScheduledRequest]| pair[1].intended_time - pair[0].intended_time;
    let is_old = |gap: Duration| gap > Duration::from_micros(700);
    // The wait for the first one of the new rate has been shortened.
    let gaps: Vec<_> = sent.windows(2).map(gap).collect();
    let old = gaps.iter().take_while(|gap| is_old(**gap)).count();
    assert!(old >= 40, "{old}");
    assert!(gaps.len() > old + 20, "{} {old}", gaps.len());
    assert!(gaps[old..].iter().all(|gap| !is_old(*gap)), "{gaps:?}");
    // The first with the new rate was handed out after the change.
    let first_new = sent[old + 1].sent_time;
    let latest = first_new + Duration::from_millis(1);
    assert!(sent[old].intended_time <= latest);
}

#[test]
fn workers_still_take_turns_after_a_rate_change() {
    // Each of them once per second.
    let mut next: Vec<f64> = told_too_late(4.0, 4)
        .iter()
        .map(|due| *due.iter().find(|due| **due >= 0.6005).unwrap())
        .collect();
    next.sort_by(f64::total_cmp);
    for pair in next.windows(2) {
        assert!((pair[1] - pair[0] - 0.25).abs() < 0.01, "{next:?}");
    }
}

/// A stop that arrives late is no reason to send more.
#[test]
fn requests_due_after_the_stop_are_not_sent() {
    let second = Duration::from_secs(1);
    let start = Instant::now() - second;
    let at = start + second / 2;
    let scheduler = ConstantRateScheduler::new(100.0, start, Some(second));
    let outcome = run_scheduler(scheduler, vec![TimerCommand::Stop { at }], 1000);
    assert_eq!(outcome, (50, 0));
}

/// A change that is announced for later does not make the timer send early.
#[test]
fn a_future_rate_change_sends_nothing_before_it_is_due() {
    let start = Instant::now();
    let change = TimerCommand::UpdateRate {
        rps: 50.0,
        at: start + Duration::from_secs(60),
    };
    let scheduler = ConstantRateScheduler::new(1.0, start + Duration::from_secs(1), None);
    let outcome = run_scheduler(scheduler, vec![change, rate_now(2.0), stop_now()], 1000);
    assert_eq!(outcome, (0, 0));
}

/// Requests with the time at which they arrived, from a timer that runs for a
/// while.
fn received_at(rps: f64, length: Duration) -> Vec<(Instant, ScheduledRequest)> {
    let start = Instant::now() + Duration::from_millis(20);
    let scheduler = ConstantRateScheduler::new(rps, start, Some(length));
    let timer = spawn_timer(vec![Box::new(scheduler)], FIRE_CHANNEL_CAPACITY);
    let requests = std::iter::from_fn(|| timer.fire_rxs[0].recv().ok());
    let requests = requests.map(|request| (Instant::now(), request)).collect();
    timer.thread.join().unwrap();
    requests
}

#[test]
fn requests_are_handed_out_shortly_before_they_are_due() {
    for rps in [50.0, 20_000.0] {
        let requests = received_at(rps, Duration::from_millis(300));
        assert_eq!(requests.len(), (rps * 0.3) as usize);
        for (received, request) in &requests {
            let lead = request.intended_time.saturating_duration_since(*received);
            assert!(lead <= HANDOUT_LEAD, "{lead:?}");
        }
        // On a busy machine, some are late.
        let in_time = |(_, r): &&(Instant, ScheduledRequest)| r.sent_time < r.intended_time;
        let in_time = requests.iter().filter(in_time).count();
        assert!(in_time > requests.len() / 10, "{in_time} at {rps}");
    }
}

/// What a worker cannot take is counted when it is due, not before: until then,
/// the worker may still make room.
/// Whether a request is given up before it is due can only be seen before that. A
/// run in which this thread was too late says nothing, so there is another one.
#[test]
fn a_full_channel_has_time_until_the_request_is_due() {
    let us = Duration::from_micros;
    let mut was_in_time = false;
    for _ in 0..500 {
        let start = Instant::now() + Duration::from_millis(10);
        // 20 at once for a worker that is stuck. Only one fits.
        let many = ConstantRateScheduler::new(1e6, start, Some(us(20)));
        // The timer gets to this one when it has tried all others.
        let last = ConstantRateScheduler::new(1.0, start + us(30), Some(us(1)));
        let timer = spawn_timer(vec![Box::new(many), Box::new(last)], 1);
        timer.fire_rxs[1].recv().unwrap();
        let dropped = timer.stats.total().dropped;
        // Before the first one that does not fit is due.
        was_in_time = Instant::now() <= start;
        timer.thread.join().unwrap();
        assert_eq!(timer.fire_rxs[0].len(), 1);
        assert_eq!(timer.stats.total().dispatched, 2);
        assert_eq!(timer.stats.total().dropped, 19);
        if was_in_time {
            assert_eq!(dropped, 0, "given up too early");
            break;
        }
    }
    assert!(was_in_time, "this machine is too busy to tell");
}

/// The others have got their requests for the next millisecond already when the
/// rate changes. The one that is stuck must not get twice as many for it.
#[test]
fn a_rate_change_keeps_the_count_exact_while_a_worker_is_stuck() {
    let start = Instant::now();
    let length = Duration::from_millis(500);
    let schedulers: Vec<Box<dyn RequestScheduler>> = (0..2)
        .map(|i| {
            let phase = i as f64 / 2.0;
            Box::new(ConstantRateScheduler::with_phase(
                5_000.0,
                start,
                Some(length),
                phase,
            )) as _
        })
        .collect();
    // The first worker never takes anything. It gets nearly 1900.
    let timer = spawn_timer(schedulers, 1000);
    let taken = timer.fire_rxs[1].clone();
    let taker =
        std::thread::spawn(move || taken.iter().map(|r| r.intended_time).collect::<Vec<_>>());
    let mut expected = 0.0;
    let mut previous = (start, 10_000.0);
    for i in 0..40 {
        std::thread::sleep(Duration::from_millis(10));
        let (rps, at) = ([4_000.0, 10_000.0][i % 2], Instant::now());
        timer
            .cmd_tx
            .send(TimerCommand::UpdateRate { rps, at })
            .unwrap();
        expected += previous.1 * (at - previous.0).as_secs_f64();
        previous = (at, rps);
    }
    expected += previous.1 * (start + length - previous.0).as_secs_f64();
    timer.thread.join().unwrap();
    drop(timer.cmd_tx);
    let per_worker: Vec<_> = timer.stats.per_worker().collect();
    let served = taker.join().unwrap();
    assert!(served.windows(2).all(|w| w[0] < w[1]));
    // Each change takes effect up to a millisecond later, and as many go up as
    // down.
    let total = timer.stats.total().due() as f64;
    assert!(
        (total - expected).abs() < 0.03 * expected,
        "{total} of {expected}"
    );
    // Both workers have the same rate all the time.
    let [stuck, other] = per_worker[..] else {
        panic!("{per_worker:?}")
    };
    assert_eq!(stuck.dispatched, 1000);
    assert_eq!(other.dispatched, served.len() as u64);
    assert!(stuck.due().abs_diff(other.due()) <= 1, "{per_worker:?}");
}

#[test]
fn stopping_does_not_dispatch_what_is_not_due() {
    let schedulers: Vec<Box<dyn RequestScheduler>> = vec![Box::new(
        ConstantRateScheduler::with_phase(0.001, Instant::now(), None, 0.5),
    )];
    let timer = spawn_timer(schedulers, 10);
    timer.cmd_tx.send(stop_now()).unwrap();
    timer.thread.join().unwrap();
    assert!(timer.fire_rxs[0].is_empty());
}

#[test]
fn an_impossible_backlog_is_counted_without_dispatching_it() {
    let start = Instant::now();
    let commands = vec![rate_now(1e9), stop_now()];
    let (dispatched, dropped) = run_overdue(1e9, Duration::from_secs(100), commands, 10);
    assert_eq!(dispatched, 10);
    let error = (dropped as f64 - 1e11).abs() / 1e11;
    assert!(error < 0.01, "{dropped}");
    assert!(start.elapsed() < Duration::from_secs(20));
}

#[test]
fn a_rate_change_neither_forgets_nor_multiplies_overdue_requests() {
    let second = Duration::from_secs(1);
    // Its end is before the changes.
    let overdue = ConstantRateScheduler::new(1000.0, Instant::now() - second, Some(second));
    let commands = vec![rate_now(1.0), rate_now(100_000.0), stop_now()];
    let (dispatched, dropped) = run_scheduler(overdue, commands, 1000);
    // Drops only if the machine is very busy.
    assert_eq!(dispatched as u64 + dropped, 1000);
}

#[test]
fn rate_changes_do_not_keep_an_overloaded_timer_from_other_commands() {
    let start = Instant::now();
    let mut commands: Vec<_> = (1..=50).map(|i| rate_now(1e9 - i as f64)).collect();
    commands.push(TimerCommand::Abort);
    let scheduler = ConstantRateScheduler::new(1e9, start - Duration::from_secs(100), None);
    run_scheduler(scheduler, commands, 10);
    assert!(start.elapsed() < Duration::from_secs(10));
}

#[test]
fn requests_after_the_end_of_the_schedule_are_not_counted_as_dropped() {
    let second = Duration::from_secs(1);
    let start = Instant::now() - 100 * second;
    let scheduler = ConstantRateScheduler::new(1e9, start, Some(second));
    let (_, dropped) = run_scheduler(scheduler, vec![stop_now()], 10);
    assert!((0.99e9..1.01e9).contains(&(dropped as f64)), "{dropped}");
}

#[test]
fn queued_rate_changes_do_not_delay_the_stop() {
    let start = Instant::now();
    let from = start - Duration::from_secs(100);
    // Half a second apart, so there is always something to catch up on.
    let mut commands: Vec<_> = (1..=200)
        .map(|i| TimerCommand::UpdateRate {
            rps: 1e9 - f64::from(i),
            at: from + Duration::from_millis(500) * i,
        })
        .collect();
    commands.push(TimerCommand::Abort);
    let scheduler = ConstantRateScheduler::new(1e9, from, None);
    run_scheduler(scheduler, commands, 10);
    // Each one alone takes 10 ms to catch up, which is 2 s for all.
    let elapsed = start.elapsed();
    assert!(elapsed < Duration::from_millis(500), "{elapsed:?}");
}

#[test]
fn no_more_requests_are_sent_than_allowed() {
    let ms = Duration::from_millis;
    let start = Instant::now();
    // The first 100 ms are the warmup.
    let permit = SendPermit::unlimited();
    permit.count_from(start + ms(100));
    permit.allow_requests(7);
    let raised = permit.clone();
    let later = std::thread::spawn(move || {
        std::thread::sleep(ms(250));
        assert!(raised.is_used_up());
        raised.allow_requests(9);
    });
    let scheduler = ConstantRateScheduler::new(1000.0, start, Some(ms(400)));
    let (sent, dropped) = run_with_permit(scheduler, vec![], 1000, Some(permit.clone()));
    later.join().unwrap();
    assert_eq!((sent, dropped), (100 + 9, 0));
    assert!(permit.is_used_up());
    // It has to go on, in case that more are allowed.
    assert!(start.elapsed() >= ms(390));
}

#[test]
fn requests_that_are_not_allowed_are_not_dropped() {
    let second = Duration::from_secs(1);
    let overdue = ConstantRateScheduler::new(1e9, Instant::now() - second, Some(second));
    let permit = SendPermit::unlimited();
    permit.allow_requests(5);
    let commands = vec![stop_now()];
    let outcome = run_with_permit(overdue, commands, 1000, Some(permit));
    assert_eq!(outcome, (5, 0));
}

#[test]
fn a_request_that_was_given_back_is_replaced() {
    let ms = Duration::from_millis;
    let start = Instant::now();
    let permit = SendPermit::unlimited();
    permit.count_from(start + ms(50));
    permit.allow_requests(3);
    let returned = permit.clone();
    let later = std::thread::spawn(move || {
        std::thread::sleep(ms(150));
        assert!(returned.is_used_up());
        // One of the warmup, which was free, and one that was not.
        returned.give_back(start + ms(10));
        assert!(returned.is_used_up());
        returned.give_back(start + ms(60));
        assert!(!returned.is_used_up());
    });
    let scheduler = ConstantRateScheduler::new(100.0, start, Some(ms(300)));
    let (sent, _) = run_with_permit(scheduler, vec![], 1000, Some(permit.clone()));
    later.join().unwrap();
    assert_eq!(sent, 5 + 3 + 1);
    // The next would have been due.
    let since = permit.used_up_since().unwrap() - start;
    assert!((ms(150)..ms(290)).contains(&since), "{since:?}");
}

/// Requests that were due long before the last one was sent do not make the time
/// in which they were sent shorter.
#[test]
fn a_timer_that_is_behind_was_sending_until_now() {
    let permit = SendPermit::unlimited();
    permit.allow_requests(5);
    let late = Duration::from_millis(50);
    let overdue = ConstantRateScheduler::new(1000.0, Instant::now(), Some(late));
    std::thread::sleep(late);
    let start = Instant::now();
    let outcome = run_with_permit(overdue, vec![], 1000, Some(permit.clone()));
    assert_eq!(outcome, (5, 0));
    assert!(permit.used_up_since().unwrap() >= start);
}

#[test]
fn a_full_channel_does_not_use_up_the_permit() {
    let second = Duration::from_secs(1);
    let overdue = ConstantRateScheduler::new(100.0, Instant::now() - second, Some(second));
    let permit = SendPermit::unlimited();
    permit.allow_requests(30);
    let stop = vec![stop_now()];
    let outcome = run_with_permit(overdue, stop, 20, Some(permit.clone()));
    assert_eq!(outcome, (20, 80));
    assert!(!permit.is_used_up());
    assert_eq!(permit.used_up_since(), None);
}

/// As after a suspension of the process: a second of requests is overdue.
#[test]
fn overdue_requests_are_not_sent_without_permission() {
    let second = Duration::from_secs(1);
    let overdue = || ConstantRateScheduler::new(100.0, Instant::now() - second, Some(second));
    for commands in [vec![], vec![rate_now(5.0)], vec![stop_now()]] {
        let expired = SendPermit::until(Instant::now());
        let (sent, dropped) = run_with_permit(overdue(), commands.clone(), 1000, Some(expired));
        assert_eq!((sent, dropped), (0, 100));

        let valid = SendPermit::until(Instant::now() + 60 * second);
        let (sent, dropped) = run_with_permit(overdue(), commands, 1000, Some(valid));
        assert_eq!(sent as u64 + dropped, 100);
        assert!(sent > 0);
    }
}

/// Somebody has to find out whether a worker is too slow, or the timer thread itself.
#[test]
fn a_worker_is_not_blamed_for_what_the_timer_thread_did_not_get_to() {
    let second = Duration::from_secs(1);
    let start = Instant::now() - second;
    for (command, dropped, by_worker) in [
        (stop_now(), [0, 90], [0, 90]),
        (TimerCommand::Abort, [100, 100], [0, 0]),
    ] {
        let mut schedulers: Vec<Box<dyn RequestScheduler>> = Vec::new();
        let (mut links, mut channels) = (Vec::new(), Vec::new());
        for capacity in [1000, 10] {
            schedulers.push(Box::new(ConstantRateScheduler::new(
                100.0,
                start,
                Some(second),
            )));
            let (fire_tx, fire_rx) = flume::bounded(capacity);
            let (control_tx, control_rx) = flume::unbounded();
            links.push(WorkerLink {
                fire_tx,
                control_tx,
            });
            channels.push((fire_rx, control_rx));
        }
        let (cmd_tx, cmd_rx) = flume::unbounded();
        cmd_tx.send(command).unwrap();
        let stats = TimerStats::new(2);
        timer_thread::timer_loop(schedulers, links, cmd_rx, stats.clone());
        assert!(stats.per_worker().map(|w| w.dropped).eq(dropped));
        assert!(stats.dropped_by_worker().eq(by_worker), "{stats:?}");
    }
}

/// Both when each is dropped by itself and when all are skipped at once.
#[test]
fn dropped_requests_of_the_warmup_are_told_apart() {
    let second = Duration::from_secs(1);
    for permit in [None, Some(SendPermit::until(Instant::now()))] {
        let start = Instant::now() - second;
        let overdue = ConstantRateScheduler::new(100.0, start, Some(second));
        let (fire_tx, _fire_rx) = flume::bounded(1);
        let (control_tx, _control_rx) = flume::unbounded();
        let link = WorkerLink {
            fire_tx,
            control_tx,
        };
        let (cmd_tx, cmd_rx) = flume::unbounded();
        cmd_tx.send(stop_now()).unwrap();
        let stats = TimerStats::new(1);
        // 40 are due before.
        stats.measure_from(start + Duration::from_millis(395));
        let sent = u64::from(permit.is_none());
        timer_thread::timer_loop_with_permit(
            vec![Box::new(overdue)],
            vec![link],
            cmd_rx,
            stats.clone(),
            permit,
            Breaks::none(),
        );
        assert_eq!(stats.total().dropped, 100 - sent);
        assert_eq!(stats.total_measured().dropped, 60);
    }
}

#[test]
fn sending_ends_when_the_permit_does() {
    let start = Instant::now();
    let permit = SendPermit::until(start + Duration::from_millis(100));
    permit.extend(start + Duration::from_millis(300));
    // Does not shorten it.
    permit.extend(start + Duration::from_millis(200));
    let scheduler = ConstantRateScheduler::new(100.0, start, None);
    let (sent, _) = run_with_permit(scheduler, vec![], 1000, Some(permit));
    assert!((28..=31).contains(&sent), "{sent}");
    assert!(start.elapsed() >= Duration::from_millis(290));
}

/// CPU time the calling thread has used.
fn cpu_time() -> Duration {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is valid for writing.
    let result = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) };
    assert_eq!(result, 0);
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

/// The kernel stops a real-time thread that is awake for more than its share.
/// A busy machine can only make the share smaller.
#[test]
fn breaks_limit_the_time_awake_at_every_rate() {
    for (rate, workers, share) in [
        (15_000.0, 1, 0.9),
        (20_000.0, 1, 0.9),
        (20_000.0, 4, 0.9),
        (100_000.0, 1, 0.9),
        (100_000.0, 4, 0.9),
        // More than any thread can send.
        (10_000_000.0, 2, 0.9),
        (100_000.0, 1, 0.55),
        // The least there is. It takes more than one break per request.
        (15_000.0, 1, 0.45),
        (20_000.0, 1, 0.45),
    ] {
        let length = Duration::from_millis(400);
        let start = Instant::now();
        let mut schedulers: Vec<Box<dyn RequestScheduler>> = Vec::new();
        let (mut links, mut kept) = (Vec::new(), Vec::new());
        for _ in 0..workers {
            let rate = rate / workers as f64;
            schedulers.push(Box::new(ConstantRateScheduler::new(rate, start, None)));
            let (fire_tx, fire_rx) = flume::bounded(1);
            // Somebody has to be there, or the worker counts as gone.
            kept.push(fire_rx);
            links.push(WorkerLink {
                fire_tx,
                control_tx: flume::unbounded().0,
            });
        }
        let (cmd_tx, cmd_rx) = flume::unbounded();
        // Unlike other ways to end, this does not count what is overdue.
        let abort = std::thread::spawn(move || {
            std::thread::sleep(length);
            cmd_tx.send(TimerCommand::Abort).unwrap();
        });
        // If permitted, because breaks are longer for others, which hides
        // that the thread takes too few. This thread ends with the test.
        #[cfg(target_os = "linux")]
        unsafe {
            let param = libc::sched_param { sched_priority: 50 };
            // SAFETY: `param` is valid.
            libc::sched_setscheduler(0, libc::SCHED_FIFO, &param);
        }
        let breaks = Breaks::with_awake_share(share);
        let stats = TimerStats::new(workers);
        let cpu = cpu_time();
        timer_thread::timer_loop_with_permit(schedulers, links, cmd_rx, stats, None, breaks);
        let awake = (cpu_time() - cpu).as_secs_f64() / start.elapsed().as_secs_f64();
        abort.join().unwrap();
        assert!(
            awake < share + 0.02,
            "{rate}/s, {workers} workers: awake {awake:.3} of the time, allowed {share}"
        );
    }
}
