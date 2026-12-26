//! Behavioral tests for the timer thread.
//!
//! These tests validate the timer thread in isolation: correct dispatch rate,
//! command forwarding, backpressure detection, and multi-worker distribution.
//!
//! The timer runs on the thread of the test, on a simulated clock
//! (`netanvil_clock::sim`). What the coordinator and the workers would do
//! meanwhile is scheduled before, and happens while the timer waits. So the
//! tests take no time, and what they count is exact. Only tests of what the
//! machine does itself are on the real clock: see the end of the file.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use netanvil_clock::sim::Sim;
use netanvil_core::timer_thread::{
    self, TimerStats, WorkerLink, FIRE_CHANNEL_CAPACITY, HANDOUT_LEAD,
};
use netanvil_core::Breaks;
use netanvil_core::ConstantRateScheduler;
use netanvil_core::PoissonScheduler;
use netanvil_core::{ScheduledRequest, SendPermit, TimerCommand, WorkerControl};
use netanvil_types::RequestScheduler;

type Schedulers = Vec<Box<dyn RequestScheduler>>;

/// Requests with the time at which a worker took them, from the start of the
/// simulation.
type Taken = Rc<RefCell<Vec<(Duration, ScheduledRequest)>>>;

fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

fn us(micros: u64) -> Duration {
    Duration::from_micros(micros)
}

fn now() -> Instant {
    netanvil_clock::now()
}

fn constant(rps: f64, start: Instant, length: Option<Duration>) -> Box<dyn RequestScheduler> {
    Box::new(ConstantRateScheduler::new(rps, start, length))
}

fn rate_now(rps: f64) -> TimerCommand {
    TimerCommand::UpdateRate { rps, at: now() }
}

fn stop_now() -> TimerCommand {
    TimerCommand::Stop { at: now() }
}

/// A timer with one worker per scheduler, and what the test has of it.
struct TestTimer {
    cmd_tx: flume::Sender<TimerCommand>,
    fire_rxs: Vec<flume::Receiver<ScheduledRequest>>,
    control_rxs: Vec<flume::Receiver<WorkerControl>>,
    stats: TimerStats,
    /// What the timer loop takes when it runs.
    parts: Option<(Schedulers, Vec<WorkerLink>, flume::Receiver<TimerCommand>)>,
}

impl TestTimer {
    fn new(schedulers: Schedulers, channel_capacity: usize) -> Self {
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
        Self {
            cmd_tx,
            fire_rxs,
            control_rxs,
            stats: TimerStats::new(links.len()),
            parts: Some((schedulers, links, cmd_rx)),
        }
    }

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

    /// Let a worker take what it has got after every `interval`.
    fn take_every(&self, sim: &Sim, worker: usize, interval: Duration) -> Taken {
        let taken = Taken::default();
        let (fire_rx, into) = (self.fire_rxs[worker].clone(), taken.clone());
        sim.every(interval, move || {
            let at = netanvil_clock::sim::elapsed();
            into.borrow_mut().extend(fire_rx.drain().map(|r| (at, r)));
        });
        taken
    }

    /// Run the timer loop on this thread until it ends. What is scheduled
    /// happens meanwhile.
    fn run(&mut self) {
        self.run_with_permit(None);
    }

    fn run_with_permit(&mut self, permit: Option<SendPermit>) {
        let (schedulers, links, cmd_rx) = self.parts.take().expect("the timer runs once");
        let stats = self.stats.clone();
        timer_thread::timer_loop_with_permit(
            schedulers,
            links,
            cmd_rx,
            stats,
            permit,
            Breaks::none(),
        );
    }

    /// The control messages that a worker has got and not read yet.
    fn control(&self, worker: usize) -> Vec<WorkerControl> {
        self.control_rxs[worker].drain().collect()
    }
}

/// When the requests that wait for a worker are due, from `start`.
fn due(fire_rx: &flume::Receiver<ScheduledRequest>, start: Instant) -> Vec<Duration> {
    fire_rx.drain().map(|r| r.intended_time - start).collect()
}

#[test]
fn timer_dispatches_at_correct_rate() {
    // 1 worker, 1000 RPS for 1 second.
    let sim = Sim::start();
    let mut timer = TestTimer::new(
        vec![constant(1000.0, sim.now(), Some(ms(1000)))],
        FIRE_CHANNEL_CAPACITY,
    );
    timer.run();

    assert_eq!(timer.fire_rxs[0].len(), 1000);
    // The timer ends with the schedule.
    assert_eq!(sim.elapsed(), ms(1000));
}

#[test]
fn timer_dispatches_at_high_rate() {
    // 1 worker, 50K RPS for 500ms: far more than fits into the channel, so
    // the worker has to keep up.
    let sim = Sim::start();
    let mut timer = TestTimer::new(
        vec![constant(50_000.0, sim.now(), Some(ms(500)))],
        FIRE_CHANNEL_CAPACITY,
    );
    let taken = timer.take_every(&sim, 0, ms(1));
    timer.run();

    let count = taken.borrow().len() + timer.fire_rxs[0].len();
    assert_eq!(count, 25_000);
    assert_eq!(timer.stats.total().dropped, 0);
}

#[test]
fn timer_rate_update_propagates_to_schedulers() {
    // Start at 100 RPS, after 500ms update to 400 RPS, run for 1s total.
    let sim = Sim::start();
    let start = sim.now();
    let mut timer = TestTimer::new(
        vec![constant(100.0, start, Some(ms(1000)))],
        FIRE_CHANNEL_CAPACITY,
    );
    timer.send_at(&sim, ms(500), || rate_now(400.0));
    timer.run();

    let due = due(&timer.fire_rxs[0], start);
    let (old, new): (Vec<_>, Vec<_>) = due.into_iter().partition(|due| *due <= ms(500));
    // The one that is due at the time of the change has been handed out before.
    assert_eq!(old, (0..=50).map(|i| ms(10 * i)).collect::<Vec<_>>());
    // The new rate begins there.
    let expected: Vec<_> = (1..200).map(|i| ms(500) + us(2500 * i)).collect();
    assert_eq!(new, expected);
}

#[test]
fn timer_target_update_forwarded_to_all_workers() {
    // 4 workers — send UpdateTargets, verify all workers receive it.
    let sim = Sim::start();
    let schedulers = (0..4).map(|_| constant(10.0, sim.now(), Some(ms(1000))));
    let mut timer = TestTimer::new(schedulers.collect(), FIRE_CHANNEL_CAPACITY);
    timer.send_at(&sim, ms(100), || {
        TimerCommand::UpdateTargets(vec!["http://new.test/".to_string()].into())
    });
    timer.send_at(&sim, ms(200), stop_now);
    timer.run();

    for worker in 0..4 {
        let messages = timer.control(worker);
        assert!(
            matches!(
                messages[..],
                [WorkerControl::UpdateTargets(_), WorkerControl::Stop { .. }]
            ),
            "worker {worker} got {messages:?}"
        );
    }
}

#[test]
fn timer_header_update_forwarded_to_all_workers() {
    // 2 workers — send UpdateMetadata, verify both receive it.
    let sim = Sim::start();
    let schedulers = (0..2).map(|_| constant(10.0, sim.now(), Some(ms(1000))));
    let mut timer = TestTimer::new(schedulers.collect(), FIRE_CHANNEL_CAPACITY);
    timer.send_at(&sim, ms(100), || {
        TimerCommand::UpdateMetadata(vec![("X-Test".into(), "value".into())])
    });
    timer.send_at(&sim, ms(200), stop_now);
    timer.run();

    for worker in 0..2 {
        let messages = timer.control(worker);
        let [WorkerControl::UpdateMetadata(headers), WorkerControl::Stop { .. }] = &messages[..]
        else {
            panic!("worker {worker} got {messages:?}");
        };
        assert_eq!(headers[..], [("X-Test".to_string(), "value".to_string())]);
    }
}

#[test]
fn timer_stop_terminates_thread_and_notifies_workers() {
    // Send Stop, verify that the loop ends and all workers get Stop.
    let sim = Sim::start();
    let start = sim.now();
    // A long duration: Stop should pre-empt it.
    let schedulers = (0..2).map(|_| constant(100.0, start, Some(ms(60_000))));
    let mut timer = TestTimer::new(schedulers.collect(), FIRE_CHANNEL_CAPACITY);
    timer.send_at(&sim, ms(200), stop_now);
    timer.run();

    // At once.
    assert_eq!(sim.elapsed(), ms(200));
    for worker in 0..2 {
        let messages = timer.control(worker);
        let [WorkerControl::Stop { at }] = messages[..] else {
            panic!("worker {worker} got {messages:?}");
        };
        assert_eq!(at, start + ms(200));
        // What was due until the stop, and nothing of the millisecond after.
        let expected: Vec<_> = (0..=20).map(|i| ms(10 * i)).collect();
        assert_eq!(due(&timer.fire_rxs[worker], start), expected);
    }
}

#[test]
fn timer_backpressure_detection() {
    // A tiny channel that nobody reads: the timer must go on without it.
    let sim = Sim::start();
    let mut timer = TestTimer::new(vec![constant(500.0, sim.now(), Some(ms(200)))], 2);
    timer.run();

    assert_eq!(timer.fire_rxs[0].len(), 2);
    let total = timer.stats.total();
    assert_eq!((total.dispatched, total.dropped), (2, 98));
    // Each was given up when it was due, so the end is that of the schedule.
    assert_eq!(sim.elapsed(), ms(200));
}

#[test]
fn timer_round_robin_distribution() {
    // 4 workers at equal rate: each gets the same.
    let sim = Sim::start();
    // 250 RPS per scheduler = 1000 total
    let schedulers = (0..4).map(|_| constant(250.0, sim.now(), Some(ms(1000))));
    let mut timer = TestTimer::new(schedulers.collect(), FIRE_CHANNEL_CAPACITY);
    timer.run();

    let counts: Vec<_> = timer.fire_rxs.iter().map(|rx| rx.len()).collect();
    assert_eq!(counts, [250; 4]);
}

#[test]
fn timer_precision_intended_times_are_accurate() {
    // The intended times are those of the schedule, whenever the timer runs.
    let sim = Sim::start();
    let start = sim.now();
    let mut timer = TestTimer::new(
        vec![constant(100.0, start, Some(ms(500)))],
        FIRE_CHANNEL_CAPACITY,
    );
    timer.run();

    let expected: Vec<_> = (0..50).map(|i| ms(10 * i)).collect();
    assert_eq!(due(&timer.fire_rxs[0], start), expected);
}

#[test]
fn timer_with_poisson_scheduler_produces_correct_count() {
    // Verify timer thread works with Poisson scheduler (exponential inter-arrivals).
    let sim = Sim::start();
    let scheduler = PoissonScheduler::with_seed(500.0, sim.now(), Some(ms(1000)), 42);
    let mut timer = TestTimer::new(vec![Box::new(scheduler)], FIRE_CHANNEL_CAPACITY);
    timer.run();

    // With a mean of 500, the count of a second is within 20% of it. Which
    // count it is depends on the seed only.
    let count = timer.fire_rxs[0].len();
    assert!((400..=600).contains(&count), "{count}");
    assert_eq!(timer.stats.total().dispatched, count as u64);
}

#[test]
fn timer_reacts_to_commands_between_distant_requests() {
    // One request per 1000 seconds: the timer spends all its time waiting.
    let sim = Sim::start();
    let start = sim.now();
    let scheduler = ConstantRateScheduler::with_phase(0.001, start, None, 0.5);
    let mut timer = TestTimer::new(vec![Box::new(scheduler)], FIRE_CHANNEL_CAPACITY);
    let taken = timer.take_every(&sim, 0, us(100));

    timer.send_at(&sim, ms(1000), || {
        TimerCommand::UpdateTargets(vec!["http://new.test/".to_string()].into())
    });
    // The timer has acted on it when the next thing happens.
    let control = timer.control_rxs[0].clone();
    sim.at(ms(1000), move || {
        let message = control.try_recv();
        assert!(matches!(message, Ok(WorkerControl::UpdateTargets(_))));
    });
    // The pending request must not wait for the old schedule either.
    timer.send_at(&sim, ms(2000), || rate_now(1000.0));
    timer.send_at(&sim, ms(3000), stop_now);
    timer.run();

    assert_eq!(sim.elapsed(), ms(3000));
    let taken = taken.borrow();
    let (taken_at, first) = taken[0];
    // Two of the 1000 seconds until the request had passed, after the half that
    // it began with. What was left of them is 498 us at the new rate.
    assert_eq!(first.intended_time, start + ms(2000) + us(498));
    assert_eq!(first.sent_time, start + ms(2000));
    assert_eq!(taken_at, ms(2000));
    assert!(matches!(timer.control(0)[..], [WorkerControl::Stop { .. }]));
}

#[test]
fn paused_timer_dispatches_nothing_until_resumed() {
    let sim = Sim::start();
    let start = sim.now();
    let mut timer = TestTimer::new(vec![constant(0.0, start, None)], FIRE_CHANNEL_CAPACITY);
    let fire_rx = timer.fire_rxs[0].clone();
    sim.at(ms(100), move || assert!(fire_rx.is_empty()));
    timer.send_at(&sim, ms(100), || rate_now(100.0));
    timer.send_at(&sim, ms(200), stop_now);
    timer.run();

    // The first one at once, and the one that is due at the stop.
    let expected: Vec<_> = (0..=10).map(|i| ms(100 + 10 * i)).collect();
    assert_eq!(due(&timer.fire_rxs[0], start), expected);
}

#[test]
fn updates_do_not_block_on_a_worker_with_a_full_channel() {
    // The workers never read anything. They must still be told.
    let sim = Sim::start();
    let schedulers = (0..2).map(|_| constant(1000.0, sim.now(), None));
    let mut timer = TestTimer::new(schedulers.collect(), 1);
    let (stats, cmd_tx) = (timer.stats.clone(), timer.cmd_tx.clone());
    sim.at(ms(10), move || {
        assert!(stats.total().dropped > 0);
        for _ in 0..100 {
            let update = TimerCommand::UpdateTargets(vec![].into());
            cmd_tx.send(update).unwrap();
        }
        cmd_tx.send(stop_now()).unwrap();
    });
    timer.run();

    assert_eq!(sim.elapsed(), ms(10));
    for worker in 0..2 {
        let messages = timer.control(worker);
        assert_eq!(messages.len(), 101);
        let is_update = |m: &WorkerControl| matches!(m, WorkerControl::UpdateTargets(_));
        assert!(messages[..100].iter().all(is_update));
        assert!(matches!(messages[100], WorkerControl::Stop { .. }));
    }
}

#[test]
fn a_disconnected_worker_does_not_stop_the_others() {
    let sim = Sim::start();
    let schedulers = (0..2).map(|_| constant(100.0, sim.now(), Some(ms(200))));
    let mut timer = TestTimer::new(schedulers.collect(), FIRE_CHANNEL_CAPACITY);
    timer.fire_rxs.remove(0);
    timer.run();
    assert_eq!(timer.fire_rxs[0].len(), 20);
    let counts: Vec<_> = timer.stats.per_worker().collect();
    // The first request tells that the worker is gone.
    assert_eq!((counts[0].dispatched, counts[0].dropped), (0, 1));
}

/// Run the timer for one worker, with all commands already waiting, and with
/// the requests of `overdue` behind it. Returns the dispatched requests and the
/// number of drops.
fn run_overdue(
    rps: f64,
    overdue: Duration,
    commands: Vec<TimerCommand>,
    capacity: usize,
) -> (usize, u64) {
    let scheduler = ConstantRateScheduler::new(rps, now() - overdue, Some(overdue));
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
    let mut timer = TestTimer::new(vec![Box::new(scheduler)], capacity);
    for command in commands {
        timer.cmd_tx.send(command).unwrap();
    }
    timer.run_with_permit(permit);
    (timer.fire_rxs[0].len(), timer.stats.total().dropped)
}

#[test]
fn requests_overdue_at_the_stop_are_dispatched_or_counted() {
    let _sim = Sim::start();
    let stop = || vec![stop_now()];
    assert_eq!(run_overdue(100.0, ms(1000), stop(), 1000), (100, 0));
    assert_eq!(run_overdue(100.0, ms(1000), stop(), 30), (30, 70));
}

#[test]
fn requests_overdue_at_an_abort_are_dropped() {
    let _sim = Sim::start();
    let abort = vec![TimerCommand::Abort];
    let outcome = run_overdue(100.0, ms(1000), abort, 1000);
    assert_eq!(outcome, (0, 100));
}

/// Workers get the abort directly, so they can be gone before the timer hears of it.
#[test]
fn requests_for_a_worker_that_has_ended_are_dropped() {
    let _sim = Sim::start();
    let scheduler = constant(100.0, now() - ms(1000), Some(ms(1000)));
    let mut timer = TestTimer::new(vec![scheduler], 1000);
    timer.fire_rxs.clear();
    // The timer finds out while it catches up.
    timer.cmd_tx.send(rate_now(50.0)).unwrap();
    timer.cmd_tx.send(TimerCommand::Abort).unwrap();
    timer.run();
    assert_eq!(timer.stats.total().dropped, 100);
}

/// When requests are skipped all at once as well as when they are dropped one by
/// one, and with a limit for their number that is not reached.
#[test]
fn drops_are_counted_for_the_worker_that_they_were_meant_for() {
    let _sim = Sim::start();
    let start = now() - ms(1000);
    for (command, dispatched) in [(stop_now(), [10, 0, 10]), (TimerCommand::Abort, [0; 3])] {
        let schedulers = [30.0, 20.0, 10.0].map(|rps| constant(rps, start, Some(ms(1000))));
        let mut timer = TestTimer::new(schedulers.into(), 10);
        // This worker has ended.
        timer.fire_rxs.remove(1);
        timer.cmd_tx.send(command).unwrap();
        let permit = SendPermit::unlimited();
        permit.allow_requests(1000);
        timer.run_with_permit(Some(permit));
        let counts: Vec<_> = timer.stats.per_worker().collect();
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
    let _sim = Sim::start();
    let commands = vec![rate_now(0.0), stop_now()];
    let outcome = run_overdue(100.0, ms(1000), commands, 1000);
    assert_eq!(outcome, (100, 0));
}

/// As if the thread had not run until the test was over: it finds what the
/// coordinator has decided, but the schedule must be the same.
#[test]
fn a_late_timer_follows_the_rate_changes_at_their_times() {
    let _sim = Sim::start();
    let start = now() - ms(1000);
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
    for (capacity, sent) in [(1000, total), (30, 30)] {
        let paused = ConstantRateScheduler::new(0.0, start, Some(ms(1000)));
        let outcome = run_scheduler(paused, commands.clone(), capacity);
        assert_eq!(outcome, (sent, (total - sent) as u64));
    }
}

/// Tell a timer that has sent 600 of 1000 requests in 0.6 of a second that the
/// rate changed at 0.5. Returns when the requests of each worker were due, in
/// seconds from the start.
fn told_too_late(rps: f64, workers: usize) -> Vec<Vec<f64>> {
    let _sim = Sim::start();
    let start = now() - ms(1000);
    let share = 1000.0 / workers as f64;
    let schedulers = (0..workers).map(|worker| -> Box<dyn RequestScheduler> {
        let phase = worker as f64 / workers as f64;
        Box::new(ConstantRateScheduler::with_phase(
            share,
            start,
            Some(ms(4000)),
            phase,
        ))
    });
    // Nobody takes anything, and nothing must be lost.
    let mut timer = TestTimer::new(schedulers.collect(), 10_000);
    // This makes it send what was due before.
    for (rps, after) in [(1001.0, 600), (rps, 500)] {
        let at = start + ms(after);
        let rate = TimerCommand::UpdateRate { rps, at };
        timer.cmd_tx.send(rate).unwrap();
    }
    // It ends with the schedule.
    timer.run();
    assert_eq!(timer.stats.total().dropped, 0);
    let seconds = |due: Duration| due.as_secs_f64();
    let due = |rx| due(rx, start).into_iter().map(seconds).collect();
    timer.fire_rxs.iter().map(due).collect()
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
    let sim = Sim::start();
    let start = sim.now();
    let mut timer = TestTimer::new(vec![constant(1000.0, start, None)], 1000);
    timer.send_at(&sim, ms(50), || rate_now(4000.0));
    timer.send_at(&sim, ms(100), stop_now);
    timer.run();

    let sent: Vec<ScheduledRequest> = timer.fire_rxs[0].drain().collect();
    let gap = |pair: &[ScheduledRequest]| pair[1].intended_time - pair[0].intended_time;
    let gaps: Vec<_> = sent.windows(2).map(gap).collect();
    // The one that was due at the time of the change had been handed out.
    let old = gaps.iter().take_while(|gap| **gap == ms(1)).count();
    assert_eq!(old, 50);
    assert_eq!(sent[old].intended_time, start + ms(50));
    assert!(sent[old].sent_time < start + ms(50));
    // The new rate begins there, with the first one handed out at the change.
    assert!(gaps[old..].iter().all(|gap| *gap == us(250)));
    assert_eq!(sent[old + 1].sent_time, start + ms(50));
    // What had been handed out before the stop is not taken back.
    let last = sent.last().unwrap();
    assert_eq!(last.intended_time, start + ms(100) + us(500));
    assert_eq!(last.sent_time, start + ms(100) - us(250));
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
    let _sim = Sim::start();
    let start = now() - ms(1000);
    let at = start + ms(500);
    let scheduler = ConstantRateScheduler::new(100.0, start, Some(ms(1000)));
    let outcome = run_scheduler(scheduler, vec![TimerCommand::Stop { at }], 1000);
    assert_eq!(outcome, (50, 0));
}

/// A change that is announced for later does not make the timer send early.
#[test]
fn a_future_rate_change_sends_nothing_before_it_is_due() {
    let _sim = Sim::start();
    let start = now();
    let change = TimerCommand::UpdateRate {
        rps: 50.0,
        at: start + ms(60_000),
    };
    let scheduler = ConstantRateScheduler::new(1.0, start + ms(1000), None);
    let outcome = run_scheduler(scheduler, vec![change, rate_now(2.0), stop_now()], 1000);
    assert_eq!(outcome, (0, 0));
}

#[test]
fn requests_are_handed_out_shortly_before_they_are_due() {
    for rps in [50.0, 20_000.0] {
        let sim = Sim::start();
        let start = sim.now() + ms(20);
        let mut timer = TestTimer::new(
            vec![constant(rps, start, Some(ms(300)))],
            FIRE_CHANNEL_CAPACITY,
        );
        let taken = timer.take_every(&sim, 0, us(50));
        timer.run();

        let mut requests = taken.take();
        let left = timer.fire_rxs[0].drain();
        requests.extend(left.map(|request| (sim.elapsed(), request)));
        assert_eq!(requests.len(), (rps * 0.3) as usize);
        for (taken_at, request) in &requests {
            // Less than the lead before it is due, and not less than what is
            // left of the lead after the time between two rounds.
            let lead = request.intended_time - request.sent_time;
            assert!(us(750) <= lead && lead < HANDOUT_LEAD, "{lead:?}");
            // The worker has it in time.
            assert!(sim.started() + *taken_at < request.intended_time);
        }
    }
}

/// What a worker cannot take is counted when it is due, not before: until then,
/// the worker may still make room.
#[test]
fn a_full_channel_has_time_until_the_request_is_due() {
    let sim = Sim::start();
    let start = sim.now() + ms(10);
    // 20 at once for a worker that is stuck. Only one fits.
    let many = ConstantRateScheduler::new(1e6, start, Some(us(20)));
    // The timer gets to this one when it has tried all others.
    let last = ConstantRateScheduler::new(1.0, start + us(30), Some(us(1)));
    let mut timer = TestTimer::new(vec![Box::new(many), Box::new(last)], 1);
    // When the first one is due: all have been tried by then, and those that
    // did not fit are due later.
    let (stats, fire_rx) = (timer.stats.clone(), timer.fire_rxs[1].clone());
    sim.at(ms(10), move || {
        assert_eq!(fire_rx.len(), 1);
        assert_eq!(stats.total().dispatched, 2);
        assert_eq!(stats.total().dropped, 0, "given up too early");
    });
    timer.run();

    assert_eq!(timer.fire_rxs[0].len(), 1);
    assert_eq!(timer.stats.total().dispatched, 2);
    assert_eq!(timer.stats.total().dropped, 19);
}

/// The others have got their requests for the next millisecond already when the
/// rate changes. The one that is stuck must not get twice as many for it.
#[test]
fn a_rate_change_keeps_the_count_exact_while_a_worker_is_stuck() {
    let sim = Sim::start();
    let start = sim.now();
    let length = ms(500);
    let schedulers = (0..2).map(|i| -> Box<dyn RequestScheduler> {
        let phase = f64::from(i) / 2.0;
        Box::new(ConstantRateScheduler::with_phase(
            5_000.0,
            start,
            Some(length),
            phase,
        ))
    });
    // The first worker never takes anything. It gets nearly 1900.
    let mut timer = TestTimer::new(schedulers.collect(), 1000);
    let taken = timer.take_every(&sim, 1, us(100));
    let mut expected = 0.0;
    let mut previous = (Duration::ZERO, 10_000.0);
    for i in 0..40 {
        let (rps, at) = ([4_000.0, 10_000.0][i % 2], ms(10 * (i as u64 + 1)));
        timer.send_at(&sim, at, move || rate_now(rps));
        expected += previous.1 * (at - previous.0).as_secs_f64();
        previous = (at, rps);
    }
    expected += previous.1 * (length - previous.0).as_secs_f64();
    timer.run();

    let per_worker: Vec<_> = timer.stats.per_worker().collect();
    let mut served: Vec<_> = taken
        .borrow()
        .iter()
        .map(|(_, r)| r.intended_time)
        .collect();
    served.extend(timer.fire_rxs[1].drain().map(|r| r.intended_time));
    assert!(served.windows(2).all(|w| w[0] < w[1]));
    // Each change takes effect with the first request that has not been handed
    // out, which is up to a millisecond later, and as many go up as down.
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
    assert_eq!(other.dropped, 0);
    assert!(stuck.due().abs_diff(other.due()) <= 1, "{per_worker:?}");
}

#[test]
fn stopping_does_not_dispatch_what_is_not_due() {
    let sim = Sim::start();
    let scheduler = ConstantRateScheduler::with_phase(0.001, sim.now(), None, 0.5);
    let outcome = run_scheduler(scheduler, vec![stop_now()], 10);
    assert_eq!(outcome, (0, 0));
    assert_eq!(sim.elapsed(), Duration::ZERO);
}

// --- More than the timer can do. ---
//
// It gives up after some time then. On a clock that stands still while the
// thread works, that would never come, so here every look at the clock takes a
// microsecond: about what it costs to try to hand out twenty requests.

const LOOK: Duration = Duration::from_micros(1);

/// As `STOP_FLUSH_TIMEOUT` and `RATE_FLUSH_TIMEOUT` of the timer thread.
const STOP_FLUSH: Duration = Duration::from_secs(1);
const RATE_FLUSH: Duration = Duration::from_millis(10);

/// What the timer does apart from catching up, at most.
const REST: Duration = Duration::from_millis(1);

#[test]
fn an_impossible_backlog_is_counted_without_dispatching_it() {
    let sim = Sim::start().read_cost(LOOK);
    let commands = vec![rate_now(1e9), stop_now()];
    let (dispatched, dropped) = run_overdue(1e9, ms(100_000), commands, 10);
    assert_eq!(dispatched, 10);
    let error = (dropped as f64 - 1e11).abs() / 1e11;
    assert!(error < 0.01, "{dropped}");
    // It tried for as long as a rate change may take. The stop only found what
    // had become due since then.
    let tried = sim.elapsed();
    assert!(
        RATE_FLUSH <= tried && tried < RATE_FLUSH + 2 * REST,
        "{tried:?}"
    );
}

#[test]
fn a_rate_change_neither_forgets_nor_multiplies_overdue_requests() {
    let _sim = Sim::start();
    // Its end is before the changes.
    let overdue = ConstantRateScheduler::new(1000.0, now() - ms(1000), Some(ms(1000)));
    let commands = vec![rate_now(1.0), rate_now(100_000.0), stop_now()];
    let outcome = run_scheduler(overdue, commands, 1000);
    assert_eq!(outcome, (1000, 0));
}

#[test]
fn rate_changes_do_not_keep_an_overloaded_timer_from_other_commands() {
    let sim = Sim::start().read_cost(LOOK);
    let mut commands: Vec<_> = (1..=50).map(|i| rate_now(1e9 - f64::from(i))).collect();
    commands.push(TimerCommand::Abort);
    let scheduler = ConstantRateScheduler::new(1e9, now() - ms(100_000), None);
    run_scheduler(scheduler, commands, 10);
    // All of them together get as much time as one.
    let tried = sim.elapsed();
    assert!(
        RATE_FLUSH <= tried && tried < RATE_FLUSH + REST,
        "{tried:?}"
    );
}

#[test]
fn requests_after_the_end_of_the_schedule_are_not_counted_as_dropped() {
    let sim = Sim::start().read_cost(LOOK);
    let start = now() - ms(100_000);
    let scheduler = ConstantRateScheduler::new(1e9, start, Some(ms(1000)));
    let (sent, dropped) = run_scheduler(scheduler, vec![stop_now()], 10);
    assert_eq!(sent as u64 + dropped, 1_000_000_000);
    // It tried for as long as a stop may take.
    let tried = sim.elapsed();
    assert!(
        STOP_FLUSH <= tried && tried < STOP_FLUSH + REST,
        "{tried:?}"
    );
}

#[test]
fn queued_rate_changes_do_not_delay_the_stop() {
    let sim = Sim::start().read_cost(LOOK);
    let from = now() - ms(100_000);
    // Half a second apart, so there is always something to catch up on.
    let mut commands: Vec<_> = (1..=200)
        .map(|i| TimerCommand::UpdateRate {
            rps: 1e9 - f64::from(i),
            at: from + ms(500) * i,
        })
        .collect();
    commands.push(TimerCommand::Abort);
    let scheduler = ConstantRateScheduler::new(1e9, from, None);
    run_scheduler(scheduler, commands, 10);
    // Each one alone may take 10 ms to catch up, which would be 2 s for all.
    let tried = sim.elapsed();
    assert!(
        RATE_FLUSH <= tried && tried < RATE_FLUSH + REST,
        "{tried:?}"
    );
}

// --- A limited number of requests, and a limited time. ---

#[test]
fn no_more_requests_are_sent_than_allowed() {
    let sim = Sim::start();
    let start = sim.now();
    // The first 100 ms are the warmup.
    let permit = SendPermit::unlimited();
    permit.count_from(start + ms(100));
    permit.allow_requests(7);
    let raised = permit.clone();
    sim.at(ms(250), move || {
        assert!(raised.is_used_up());
        raised.allow_requests(9);
    });
    let scheduler = ConstantRateScheduler::new(1000.0, start, Some(ms(400)));
    let outcome = run_with_permit(scheduler, vec![], 1000, Some(permit.clone()));
    assert_eq!(outcome, (100 + 9, 0));
    assert!(permit.is_used_up());
    // It has to go on, in case that more are allowed: until the last request
    // of the schedule has been dealt with.
    assert!(
        sim.elapsed() >= ms(399) - HANDOUT_LEAD,
        "{:?}",
        sim.elapsed()
    );
}

#[test]
fn requests_that_are_not_allowed_are_not_dropped() {
    let _sim = Sim::start().read_cost(LOOK);
    let overdue = ConstantRateScheduler::new(1e9, now() - ms(1000), Some(ms(1000)));
    let permit = SendPermit::unlimited();
    permit.allow_requests(5);
    let commands = vec![stop_now()];
    let outcome = run_with_permit(overdue, commands, 1000, Some(permit));
    assert_eq!(outcome, (5, 0));
}

#[test]
fn a_request_that_was_given_back_is_replaced() {
    let sim = Sim::start();
    let start = sim.now();
    let permit = SendPermit::unlimited();
    permit.count_from(start + ms(50));
    permit.allow_requests(3);
    let returned = permit.clone();
    sim.at(ms(150), move || {
        assert!(returned.is_used_up());
        // One of the warmup, which was free, and one that was not.
        returned.give_back(start + ms(10));
        assert!(returned.is_used_up());
        returned.give_back(start + ms(60));
        assert!(!returned.is_used_up());
    });
    let scheduler = ConstantRateScheduler::new(100.0, start, Some(ms(300)));
    let mut timer = TestTimer::new(vec![Box::new(scheduler)], 1000);
    timer.run_with_permit(Some(permit.clone()));

    let due = due(&timer.fire_rxs[0], start);
    // Five of the warmup, three that were allowed, and the next one that was
    // due after one had come back.
    let expected = [0, 10, 20, 30, 40, 50, 60, 70, 160].map(ms);
    assert_eq!(due, expected);
    // The one after it would have been due.
    assert_eq!(permit.used_up_since(), Some(start + ms(170)));
}

/// Requests that were due long before the last one was sent do not make the time
/// in which they were sent shorter.
#[test]
fn a_timer_that_is_behind_was_sending_until_now() {
    let _sim = Sim::start();
    let permit = SendPermit::unlimited();
    permit.allow_requests(5);
    let late = ms(50);
    let overdue = ConstantRateScheduler::new(1000.0, now(), Some(late));
    netanvil_clock::blocking::sleep(late);
    let start = now();
    let outcome = run_with_permit(overdue, vec![], 1000, Some(permit.clone()));
    assert_eq!(outcome, (5, 0));
    assert_eq!(permit.used_up_since(), Some(start));
}

#[test]
fn a_full_channel_does_not_use_up_the_permit() {
    let _sim = Sim::start();
    let overdue = ConstantRateScheduler::new(100.0, now() - ms(1000), Some(ms(1000)));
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
    let _sim = Sim::start();
    let overdue = || ConstantRateScheduler::new(100.0, now() - ms(1000), Some(ms(1000)));
    for commands in [vec![], vec![rate_now(5.0)], vec![stop_now()]] {
        let expired = SendPermit::until(now());
        let outcome = run_with_permit(overdue(), commands.clone(), 1000, Some(expired));
        assert_eq!(outcome, (0, 100));

        let valid = SendPermit::until(now() + ms(60_000));
        let outcome = run_with_permit(overdue(), commands, 1000, Some(valid));
        assert_eq!(outcome, (100, 0));
    }
}

/// Somebody has to find out whether a worker is too slow, or the timer thread itself.
#[test]
fn a_worker_is_not_blamed_for_what_the_timer_thread_did_not_get_to() {
    let _sim = Sim::start();
    let second = Duration::from_secs(1);
    let start = now() - second;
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
    let _sim = Sim::start();
    for permit in [None, Some(SendPermit::until(now()))] {
        let start = now() - ms(1000);
        let mut timer = TestTimer::new(vec![constant(100.0, start, Some(ms(1000)))], 1);
        timer.cmd_tx.send(stop_now()).unwrap();
        // 40 are due before.
        timer.stats.measure_from(start + ms(395));
        let sent = u64::from(permit.is_none());
        timer.run_with_permit(permit);
        assert_eq!(timer.stats.total().dropped, 100 - sent);
        assert_eq!(timer.stats.total_measured().dropped, 60);
    }
}

#[test]
fn sending_ends_when_the_permit_does() {
    let sim = Sim::start();
    let start = sim.now();
    let permit = SendPermit::until(start + ms(100));
    permit.extend(start + ms(300));
    // Does not shorten it.
    permit.extend(start + ms(200));
    let scheduler = ConstantRateScheduler::new(100.0, start, None);
    let outcome = run_with_permit(scheduler, vec![], 1000, Some(permit));
    // Not the one that is due at the end.
    assert_eq!(outcome, (30, 0));
    assert_eq!(sim.elapsed(), ms(300));
}

// --- On the real clock: what the machine does. ---

/// The timer loop on a thread of its own, as in a test.
fn spawn_timer(scheduler: Box<dyn RequestScheduler>) -> (TestTimer, std::thread::JoinHandle<()>) {
    let mut timer = TestTimer::new(vec![scheduler], FIRE_CHANNEL_CAPACITY);
    let (schedulers, links, cmd_rx) = timer.parts.take().unwrap();
    let stats = timer.stats.clone();
    let thread = std::thread::Builder::new()
        .name("test-timer".into())
        .spawn(move || timer_thread::timer_loop(schedulers, links, cmd_rx, stats))
        .unwrap();
    (timer, thread)
}

/// The waits of the timer are real ones outside of a simulation.
#[test]
fn the_real_clock_sets_the_pace_of_a_real_timer() {
    let start = Instant::now();
    let (timer, thread) = spawn_timer(constant(200.0, start, Some(ms(250))));
    thread.join().unwrap();
    assert_eq!(timer.fire_rxs[0].len(), 50);
    // The last one is due after 245 ms, and handed out a millisecond before.
    assert!(start.elapsed() >= ms(244), "{:?}", start.elapsed());
    let late = |r: ScheduledRequest| r.sent_time.saturating_duration_since(r.intended_time);
    // However busy the machine is, nothing is handed out too early.
    let early = |r: ScheduledRequest| r.intended_time.saturating_duration_since(r.sent_time);
    let requests: Vec<_> = timer.fire_rxs[0].drain().collect();
    assert!(requests.iter().all(|r| early(*r) <= HANDOUT_LEAD));
    let _ = late;
}

/// A command from another thread ends a wait of any length.
#[test]
fn a_real_timer_reacts_to_commands_between_distant_requests() {
    // One request per 1000 seconds.
    let scheduler = ConstantRateScheduler::with_phase(0.001, Instant::now(), None, 0.5);
    let (timer, thread) = spawn_timer(Box::new(scheduler));
    let timeout = Duration::from_secs(5);

    let at = Instant::now();
    let rate = TimerCommand::UpdateRate { rps: 1000.0, at };
    timer.cmd_tx.send(rate).unwrap();
    assert!(timer.fire_rxs[0].recv_timeout(timeout).is_ok());

    let at = Instant::now();
    timer.cmd_tx.send(TimerCommand::Stop { at }).unwrap();
    let stopped = |message| matches!(message, WorkerControl::Stop { .. });
    assert!(timer.control_rxs[0]
        .recv_timeout(timeout)
        .is_ok_and(stopped));
    thread.join().unwrap();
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
