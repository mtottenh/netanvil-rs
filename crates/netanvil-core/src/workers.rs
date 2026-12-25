//! What each worker does, for whoever looks for the one that is in trouble.
//!
//! The coordinator merges the reports of the workers and forgets which was whose.
//! While an observer is interested, it also adds them up for each worker.

use std::time::{Duration, Instant};

use netanvil_metrics::WorkerWindow;
use netanvil_types::target::Targets;
use netanvil_types::MetricsSnapshot;

use crate::saturation::SaturationDetector;
use crate::timer_thread::{HandoutCounts, TimerStats};

/// What the workers did between two ticks.
pub struct WorkersUpdate<'a> {
    /// Whether this is the first one: nothing was sent before.
    pub is_first: bool,
    /// The time between them, without what comes after the end of the test.
    pub length: Duration,
    /// Requests that were due in this time, from the rate that was in force.
    pub due: f64,
    /// Those that the timer thread has handed to the workers, and those that it
    /// dropped because a worker was too far behind, or it was itself too late.
    pub handed_out: u64,
    pub dropped: u64,
    /// What each worker did. Empty if the observer was not interested in all of this
    /// time.
    pub workers: &'a [WorkerWindow],
    /// For how long each of them has not reported, if that is too long.
    pub silent: &'a [Option<Duration>],
}

impl WorkersUpdate<'_> {
    /// Requests that the timer thread dropped because it was itself too late. Only
    /// known together with the workers.
    pub fn missed(&self) -> u64 {
        let for_workers = self.workers.iter().map(|worker| worker.dropped).sum();
        // This was read before them, so they can be ahead.
        self.dropped.saturating_sub(for_workers)
    }
}

/// Is told what each worker does, in the thread that controls the test. It must
/// never wait there.
pub trait WorkersObserver {
    /// Whether to tell the workers apart until the next tick. Each report of a worker
    /// costs about 10 µs then.
    fn is_interested(&self) -> bool;

    /// Called at each tick before `on_progress`.
    fn update(&mut self, update: &WorkersUpdate);

    /// Somebody has given the running test other targets.
    fn new_targets(&mut self, _targets: &Targets) {}
}

/// The observer and what it is going to be told.
pub(crate) struct WorkersWatch {
    observer: Box<dyn WorkersObserver>,
    is_interested: bool,
    is_first: bool,
    since: Instant,
    windows: Vec<WorkerWindow>,
    /// What the timer thread had counted at the last tick: all that it handed out
    /// and dropped, and what it dropped because of each worker.
    handed_out: HandoutCounts,
    dropped: Vec<u64>,
}

impl WorkersWatch {
    pub fn new(observer: Box<dyn WorkersObserver>, num_workers: usize, start: Instant) -> Self {
        Self {
            is_interested: observer.is_interested(),
            observer,
            is_first: true,
            since: start,
            windows: vec![WorkerWindow::default(); num_workers],
            handed_out: HandoutCounts::default(),
            dropped: vec![0; num_workers],
        }
    }

    pub fn add(&mut self, worker: usize, report: &MetricsSnapshot) {
        if self.is_interested {
            self.windows[worker].add(report);
        }
    }

    pub fn new_targets(&mut self, targets: &Targets) {
        self.observer.new_targets(targets);
    }

    pub fn tick(&mut self, now: Instant, saturation: &SaturationDetector, timer: &TimerStats) {
        let was_interested = self.is_interested;
        self.is_interested = self.observer.is_interested();
        // First, see `WorkersUpdate::missed`.
        let handed_out = timer.total();
        let new = handed_out.since(std::mem::replace(&mut self.handed_out, handed_out));
        let dropped = self.dropped.iter_mut().zip(timer.dropped_by_worker());
        for (window, (last, dropped)) in self.windows.iter_mut().zip(dropped) {
            window.dropped = dropped - std::mem::replace(last, dropped);
        }
        let known = 0..if was_interested {
            self.windows.len()
        } else {
            0
        };
        let silent = known.clone().map(|w| saturation.silence(w, now));
        self.observer.update(&WorkersUpdate {
            is_first: std::mem::take(&mut self.is_first),
            length: (saturation.within_test(now)).saturating_duration_since(self.since),
            due: saturation.due_in_last_tick(),
            handed_out: new.dispatched,
            dropped: new.dropped,
            silent: &silent.collect::<Vec<_>>(),
            workers: &self.windows[known],
        });
        self.windows.fill(WorkerWindow::default());
        self.since = now;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use netanvil_metrics::{AggregateMetrics, HdrMetricsCollector};
    use netanvil_types::MetricsCollector;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    const TICK: Duration = Duration::from_secs(1);

    #[derive(Clone, Default)]
    struct Curious {
        is_interested: Rc<Cell<bool>>,
        /// Requests and drops by worker, those silent, and those that the timer thread
        /// missed.
        told: Rc<RefCell<Vec<Told>>>,
        /// Requests that were due, handed out and dropped.
        sums: Rc<RefCell<Vec<(f64, u64, u64)>>>,
        lengths: Rc<RefCell<Vec<Duration>>>,
        updates: Rc<Cell<u32>>,
    }

    type Told = (Vec<u64>, Vec<u64>, Vec<bool>, u64);

    impl WorkersObserver for Curious {
        fn is_interested(&self) -> bool {
            self.is_interested.get()
        }

        fn update(&mut self, update: &WorkersUpdate) {
            let earlier = self.updates.replace(self.updates.get() + 1);
            assert_eq!(update.is_first, earlier == 0);
            self.lengths.borrow_mut().push(update.length);
            self.sums
                .borrow_mut()
                .push((update.due.round(), update.handed_out, update.dropped));
            assert_eq!(update.workers.len(), update.silent.len());
            if update.workers.is_empty() {
                return;
            }
            let workers = update.workers.iter();
            self.told.borrow_mut().push((
                workers.clone().map(|w| w.counts.requests).collect(),
                workers.map(|w| w.dropped).collect(),
                update.silent.iter().map(Option::is_some).collect(),
                update.missed(),
            ));
        }
    }

    #[test]
    fn each_worker_is_told_apart_while_somebody_is_interested() {
        let start = Instant::now();
        let mut saturation = SaturationDetector::new(2, start, 10 * TICK, TICK);
        saturation.start(100.0);
        let timer = TimerStats::new(2);
        let curious = Curious::default();
        let mut watch = WorkersWatch::new(Box::new(curious.clone()), 2, start);
        let mut now = start;
        // `dropped` is what the timer thread drops for the second worker.
        let mut tick = |reports: &[(usize, u64)], dropped: u64| {
            now += TICK;
            for &(worker, requests) in reports {
                let mut report = HdrMetricsCollector::new(0, vec![], false).snapshot();
                report.counts.requests = requests;
                watch.add(worker, &report);
                saturation.observe_at(worker, &report, now);
            }
            timer.count_drops(1, dropped, now);
            let sent: u64 = reports.iter().map(|(_, requests)| requests).sum();
            timer.count_dispatched(0, sent, now);
            // The timer thread itself is late once.
            if sent == 50 {
                timer.count_skipped(1, [1, 3]);
            }
            let nothing = AggregateMetrics::new();
            saturation.tick(now, &nothing, &nothing, &timer, 100.0);
            watch.tick(now, &saturation, &timer);
        };

        // Nobody wants to know. What was dropped then must not be reported later.
        tick(&[(0, 1), (1, 1)], 7);
        assert!(curious.told.borrow().is_empty());
        // From now on. What this tick has seen so far is not all of it.
        curious.is_interested.set(true);
        tick(&[(0, 1), (1, 1)], 5);
        assert!(curious.told.borrow().is_empty());

        tick(&[(0, 60), (1, 20), (0, 3)], 2);
        // The second worker stops to report, which counts after a while.
        tick(&[(0, 50)], 0);
        curious.is_interested.set(false);
        tick(&[(0, 40)], 0);
        tick(&[(0, 30)], 0);
        assert_eq!(
            *curious.told.borrow(),
            [
                (vec![63, 20], vec![0, 2], vec![false; 2], 0),
                (vec![50, 0], vec![0, 0], vec![false; 2], 4),
                (vec![40, 0], vec![0, 0], vec![false, true], 0),
            ]
        );
        // All together are known also without that.
        let of_all = [
            (100.0, 2, 7),
            (100.0, 2, 5),
            (100.0, 83, 2),
            (100.0, 50, 4),
            (100.0, 40, 0),
            (100.0, 30, 0),
        ];
        assert_eq!(*curious.sums.borrow(), of_all);
        assert_eq!(*curious.lengths.borrow(), [TICK; 6]);
    }

    #[test]
    fn the_last_interval_ends_with_the_test() {
        let start = Instant::now();
        let mut saturation = SaturationDetector::new(1, start, 3 * TICK / 2, TICK);
        saturation.start(100.0);
        let (timer, nothing) = (TimerStats::new(1), AggregateMetrics::new());
        let curious = Curious::default();
        curious.is_interested.set(true);
        let mut watch = WorkersWatch::new(Box::new(curious.clone()), 1, start);
        for now in [start + TICK, start + 2 * TICK] {
            saturation.tick(now, &nothing, &nothing, &timer, 100.0);
            watch.tick(now, &saturation, &timer);
        }
        assert_eq!(*curious.lengths.borrow(), [TICK, TICK / 2]);
        let due = curious.sums.take().into_iter().map(|(due, ..)| due);
        assert!(due.eq([100.0, 50.0]));
    }
}
