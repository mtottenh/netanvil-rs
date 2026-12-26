//! Dedicated timer thread for request scheduling.
//!
//! The timer thread owns all per-worker schedulers and hands requests to the I/O
//! workers via bounded channels. It does so in rounds, a little before the
//! requests are due, and each worker starts them by its own clock. So it does not
//! matter if this thread wakes up late, as long as that is less than
//! [`HANDOUT_LEAD`], and it can sleep between the rounds at any rate.
//!
//! A request that was handed out counts and is not taken back. The rate and the
//! end of the test therefore change up to that much later than requested.
//!
//! See `docs/architecture.md` for how it fits into the engine.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use netanvil_clock::owned;

use crate::breaks::Breaks;
use crate::command::{ScheduledRequest, TimerCommand, WorkerControl};
use crate::scheduler::is_valid_rate;
use netanvil_types::{NextRequest, RequestScheduler};

/// What the timer thread did with the requests of each worker. The coordinator
/// reads it while the timer thread runs, without a channel: under saturation,
/// when this matters most, the threads may not get to their messages.
///
/// The timer thread counts and not the workers, because a worker that is stuck
/// cannot count anything.
#[derive(Debug, Clone)]
pub struct TimerStats {
    workers: Arc<[WorkerCounters]>,
    /// Requests due before this time are warmup. Not set = none are.
    measure_from: Arc<OnceLock<Instant>>,
}

/// Each on a cache line of its own. Two values each: requests of the warmup, and
/// of the measured part of the test.
#[derive(Debug, Default)]
#[repr(align(64))]
struct WorkerCounters {
    dispatched: [AtomicU64; 2],
    dropped: [AtomicU64; 2],
    /// Those of all that were dropped for which the timer thread was in time.
    dropped_by_worker: AtomicU64,
}

/// Requests that were due for one worker, or for all of them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HandoutCounts {
    /// Handed to the worker.
    pub dispatched: u64,
    /// Not handed to it, because it was behind or gone, or the timer thread did
    /// not get to them in time.
    pub dropped: u64,
}

impl HandoutCounts {
    pub fn due(&self) -> u64 {
        self.dispatched + self.dropped
    }

    /// What was added since `earlier`.
    pub fn since(&self, earlier: Self) -> Self {
        Self {
            dispatched: self.dispatched - earlier.dispatched,
            dropped: self.dropped - earlier.dropped,
        }
    }
}

impl std::iter::Sum for HandoutCounts {
    fn sum<I: Iterator<Item = Self>>(counts: I) -> Self {
        counts.fold(Self::default(), |a, b| Self {
            dispatched: a.dispatched + b.dispatched,
            dropped: a.dropped + b.dropped,
        })
    }
}

/// Only one thread writes these counters, so it needs no atomic addition, which
/// is much slower.
fn add(counter: &AtomicU64, count: u64) {
    counter.store(counter.load(Ordering::Relaxed) + count, Ordering::Relaxed);
}

impl TimerStats {
    pub fn new(num_workers: usize) -> Self {
        Self {
            workers: (0..num_workers).map(|_| Default::default()).collect(),
            measure_from: Arc::new(OnceLock::new()),
        }
    }

    /// Requests that are due before `time` are warmup. To be called once, before
    /// the timer thread starts.
    pub fn measure_from(&self, time: Instant) {
        let _ = self.measure_from.set(time);
    }

    /// 0 if a request belongs to the warmup, or else 1. As for the requests that a
    /// worker gets, that depends on when it was due and not on when that was
    /// decided.
    fn part(&self, due: Instant) -> usize {
        usize::from(self.measure_from.get().map_or(true, |&from| due >= from))
    }

    /// Count requests that were due at this time and handed to this worker. Like
    /// `count_drops`, only for the timer thread.
    pub fn count_dispatched(&self, worker: usize, count: u64, due: Instant) {
        add(&self.workers[worker].dispatched[self.part(due)], count);
    }

    /// Count requests that were due for this worker at this time but not sent.
    /// The worker is too far behind, or gone.
    pub fn count_drops(&self, worker: usize, count: u64, due: Instant) {
        add(&self.workers[worker].dropped[self.part(due)], count);
        add(&self.workers[worker].dropped_by_worker, count);
    }

    /// The same for requests of the warmup and of the time after it that the timer
    /// thread did not get to in time.
    pub(crate) fn count_skipped(&self, worker: usize, counts: [u64; 2]) {
        for (counter, count) in self.workers[worker].dropped.iter().zip(counts) {
            add(counter, count);
        }
    }

    /// Of each worker, over the whole test.
    pub fn per_worker(&self) -> impl Iterator<Item = HandoutCounts> + '_ {
        self.workers
            .iter()
            .map(|worker| [worker.counts(0), worker.counts(1)].into_iter().sum())
    }

    /// The same without the warmup.
    pub fn per_worker_measured(&self) -> impl Iterator<Item = HandoutCounts> + '_ {
        self.workers.iter().map(|worker| worker.counts(1))
    }

    /// Requests that were dropped because of the worker itself, over the whole test.
    pub fn dropped_by_worker(&self) -> impl Iterator<Item = u64> + '_ {
        let count = |worker: &WorkerCounters| worker.dropped_by_worker.load(Ordering::Relaxed);
        self.workers.iter().map(count)
    }

    /// Of all workers, over the whole test.
    pub fn total(&self) -> HandoutCounts {
        self.per_worker().sum()
    }

    /// The same without the warmup.
    pub fn total_measured(&self) -> HandoutCounts {
        self.per_worker_measured().sum()
    }
}

impl WorkerCounters {
    fn counts(&self, part: usize) -> HandoutCounts {
        HandoutCounts {
            dispatched: self.dispatched[part].load(Ordering::Relaxed),
            dropped: self.dropped[part].load(Ordering::Relaxed),
        }
    }
}

/// Until when, and how many, requests may be sent. Clones share both.
///
/// The timer thread checks it before each request. A process that was suspended
/// past the end therefore does not send what it has missed, and a test with a
/// limited number of requests does not send one more.
#[derive(Debug, Clone)]
pub struct SendPermit {
    created: Instant,
    /// Nanoseconds from `created`.
    expires: Arc<AtomicU64>,
    budget: Arc<Budget>,
}

/// Requests that count for the result.
#[derive(Debug)]
struct Budget {
    /// `u64::MAX` = unlimited.
    allowed: AtomicU64,
    sent: AtomicU64,
    /// When the first request is due that is not allowed, in nanoseconds from
    /// the creation of the permit. `u64::MAX` = not known.
    exceeded_at: AtomicU64,
    /// Requests that are due before this time do not count.
    counted_from: OnceLock<Instant>,
}

impl SendPermit {
    pub fn unlimited() -> Self {
        Self {
            created: netanvil_clock::now(),
            expires: Arc::new(AtomicU64::new(u64::MAX)),
            budget: Arc::new(Budget {
                allowed: AtomicU64::new(u64::MAX),
                sent: AtomicU64::new(0),
                exceeded_at: AtomicU64::new(u64::MAX),
                counted_from: OnceLock::new(),
            }),
        }
    }

    pub fn until(expires: Instant) -> Self {
        let permit = Self::unlimited();
        permit.expires.store(0, Ordering::Relaxed);
        permit.extend(expires);
        permit
    }

    /// Allow sending until this time, if it was not allowed for longer already.
    pub fn extend(&self, expires: Instant) {
        let nanos = self.nanos_until(expires);
        self.expires.fetch_max(nanos, Ordering::Relaxed);
    }

    fn nanos_until(&self, time: Instant) -> u64 {
        let length = time.saturating_duration_since(self.created);
        u64::try_from(length.as_nanos()).unwrap_or(u64::MAX)
    }

    pub fn expires(&self) -> Instant {
        self.created + Duration::from_nanos(self.expires.load(Ordering::Relaxed))
    }

    pub fn has_expired(&self) -> bool {
        netanvil_clock::now() >= self.expires()
    }

    /// Allow this many requests in total, including those already sent, but not
    /// those that were given back. While they are used up, the schedule goes on
    /// without sending.
    pub fn allow_requests(&self, total: u64) {
        self.budget.allowed.store(total, Ordering::Relaxed);
    }

    /// How many requests are allowed in total, see
    /// [`allow_requests`](Self::allow_requests). `None` = as many as are due.
    pub fn allowed_requests(&self) -> Option<u64> {
        let allowed = self.budget.allowed.load(Ordering::Relaxed);
        (allowed != u64::MAX).then_some(allowed)
    }

    /// Whether all requests that are allowed have been sent.
    pub fn is_used_up(&self) -> bool {
        let sent = self.budget.sent.load(Ordering::Relaxed);
        sent >= self.budget.allowed.load(Ordering::Relaxed)
    }

    /// Since when the test lacks requests: the time at which the first one is
    /// due that is not allowed. That can be in the future. The time until then
    /// belongs to the requests that were sent, so `n` requests at a rate of `r`
    /// take `n / r`. `None` as long as more are allowed.
    pub fn used_up_since(&self) -> Option<Instant> {
        let nanos = self.budget.exceeded_at.load(Ordering::Relaxed);
        (self.is_used_up() && nanos != u64::MAX).then(|| self.created + Duration::from_nanos(nanos))
    }

    /// Requests that are due before this time (the warmup) are free.
    pub fn count_from(&self, time: Instant) {
        let _ = self.budget.counted_from.set(time);
    }

    fn counts(&self, intended_time: Instant) -> bool {
        let from = self.budget.counted_from.get();
        from.map_or(true, |from| intended_time >= *from)
    }

    /// Use the permission for one request. Only the timer thread does that.
    fn take(&self) -> bool {
        if self.is_used_up() {
            return false;
        }
        self.budget.sent.fetch_add(1, Ordering::Relaxed);
        self.budget.exceeded_at.store(u64::MAX, Ordering::Relaxed);
        true
    }

    /// The request that was due at this time is not sent after all, so another
    /// one may be. Whoever notices it says so at once: the requests would run
    /// out if they were only replaced after the next report.
    pub fn give_back(&self, intended_time: Instant) {
        if self.counts(intended_time) {
            self.budget.sent.fetch_sub(1, Ordering::Relaxed);
        }
    }

    /// No request is allowed from `time` on. Later times change nothing.
    fn exceeded(&self, time: Instant) {
        let nanos = self.nanos_until(time);
        self.budget.exceeded_at.fetch_min(nanos, Ordering::Relaxed);
    }
}

/// Handle for the coordinator to communicate with the timer thread.
pub struct TimerThreadHandle {
    pub command_tx: flume::Sender<TimerCommand>,
    pub thread: Option<netanvil_clock::thread::JoinHandle>,
    /// The coordinator reads these each tick.
    pub stats: TimerStats,
}

impl Drop for TimerThreadHandle {
    /// Ends the test threads if the coordinator goes away without stopping
    /// them, for example because a progress callback panicked.
    fn drop(&mut self) {
        let _ = self.command_tx.send(TimerCommand::Abort);
        if let Some(thread) = self.thread.take() {
            crate::leftover::leave_behind(thread);
        }
    }
}

/// Default capacity for bounded fire channels (timer → I/O worker).
///
/// At 100K RPS per worker this provides ~10ms of buffering, enough to
/// absorb I/O jitter without masking real backpressure.
pub const FIRE_CHANNEL_CAPACITY: usize = 1024;

/// How long before they are due requests are handed to their worker, at most.
pub const HANDOUT_LEAD: Duration = Duration::from_millis(1);

/// Time between two rounds. More of them would cost CPU time. With less, more of
/// the lead would be used up before a round has begun.
const ROUND: Duration = Duration::from_micros(250);

/// What a round costs the timer thread, and each request in it. That was about 10
/// us and 150 ns with one worker. A request costs more here because other machines
/// are slower, and because more workers have to be woken up more often.
const ROUND_COST: Duration = Duration::from_micros(10);
const REQUEST_COST: Duration = Duration::from_nanos(500);

/// The part of a CPU that the timer thread uses at this total rate, roughly.
pub fn timer_cpu_share(rps: f64) -> f64 {
    let rounds = rps.min(1.0 / ROUND.as_secs_f64());
    (rounds * ROUND_COST.as_secs_f64() + rps * REQUEST_COST.as_secs_f64()).min(1.0)
}

/// How long the timer may spend on catching up with overdue requests when it is
/// told to stop. Only reached at rates far beyond what it can dispatch.
const STOP_FLUSH_TIMEOUT: Duration = Duration::from_secs(1);

/// The same for a rate change. A controller may send one per tick, so this must
/// be short compared to a tick, or an overloaded timer would never get to its
/// other commands.
const RATE_FLUSH_TIMEOUT: Duration = Duration::from_millis(10);

/// The timer thread's channels to one I/O worker.
pub struct WorkerLink {
    /// Hot path, bounded: a full channel means the worker cannot keep up, and
    /// the request is dropped and counted.
    pub fire_tx: flume::Sender<ScheduledRequest>,
    /// Rare control messages, unbounded: sending never blocks the timer, and a
    /// backlog of fire events cannot delay or displace them.
    pub control_tx: flume::Sender<WorkerControl>,
}

/// Run the timer thread loop.
///
/// Owns all schedulers, uses a min-heap to select the next event across
/// all workers, dispatches [`ScheduledRequest`]s via bounded channels.
///
/// Blocks until every schedule has reached its end or a `Stop`/`Abort` command
/// arrives. Commands are handled while waiting for the next event, so they take
/// effect immediately even at very low rates. Workers are always told to stop
/// before this function returns.
///
/// Requests that are due when `Stop` arrives are still dispatched: that the
/// timer did not get to them in time must not make them disappear. When `Abort`
/// arrives, they count as dropped.
pub fn timer_loop(
    schedulers: Vec<Box<dyn RequestScheduler>>,
    workers: Vec<WorkerLink>,
    cmd_rx: flume::Receiver<TimerCommand>,
    stats: TimerStats,
) {
    timer_loop_with_permit(schedulers, workers, cmd_rx, stats, None, Breaks::none());
}

/// Like [`timer_loop`], but only sends what the permit allows, and ends when it
/// has expired. Requests that are overdue by then count as dropped. Those that
/// are due while the allowed number is used up do not.
///
/// A thread with real-time priority needs `breaks`, or the kernel stops it now
/// and then for much longer.
pub fn timer_loop_with_permit(
    schedulers: Vec<Box<dyn RequestScheduler>>,
    workers: Vec<WorkerLink>,
    cmd_rx: flume::Receiver<TimerCommand>,
    stats: TimerStats,
    permit: Option<SendPermit>,
    breaks: Breaks,
) {
    netanvil_clock::run_owned(timer_task(
        schedulers, workers, cmd_rx, stats, permit, breaks,
    ));
}

/// [`timer_loop_with_permit`] as a future that only waits through
/// [`netanvil_clock::owned`]. On a thread of its own those waits keep the
/// thread, and the future is done when it has been polled once. As a task of a
/// simulation it lets the other threads of the engine go on while it waits.
pub async fn timer_task(
    schedulers: Vec<Box<dyn RequestScheduler>>,
    workers: Vec<WorkerLink>,
    cmd_rx: flume::Receiver<TimerCommand>,
    stats: TimerStats,
    permit: Option<SendPermit>,
    breaks: Breaks,
) {
    assert_eq!(schedulers.len(), workers.len(), "one scheduler per worker");
    assert_eq!(stats.workers.len(), workers.len(), "counters per worker");
    tracing::info!(num_workers = workers.len(), "timer thread starting");

    let mut timer = Timer {
        schedulers,
        workers: workers.into_iter().map(Some).collect(),
        heap: BinaryHeap::new(),
        rate_per_worker: None,
        settled_until: None,
        next_round: netanvil_clock::now(),
        held_back: Vec::new(),
        stats,
        drops: 0,
        permit,
        breaks,
    };
    let end = timer.run(&cmd_rx).await;

    let total = timer.stats.total();
    tracing::info!(
        total_dispatched = total.dispatched,
        total_dropped = total.dropped,
        ?end,
        "timer loop finished, stopping workers"
    );
    timer.broadcast(|| match end {
        End::ScheduleComplete | End::Stopped | End::Expired => WorkerControl::Stop {
            at: netanvil_clock::now(),
        },
        End::Aborted => WorkerControl::Abort,
    });
}

#[derive(Debug, Clone, Copy)]
enum End {
    ScheduleComplete,
    Stopped,
    /// Sending is not permitted any more.
    Expired,
    Aborted,
}

/// What the timer is currently waiting for.
enum Wait {
    /// The next event is due at this time.
    Event(Instant),
    /// Nothing is scheduled (paused, or the next event is past the end of the
    /// test), but a rate change before this time could change that.
    Idle(Option<Instant>),
    Complete,
}

struct Timer {
    schedulers: Vec<Box<dyn RequestScheduler>>,
    /// `None` once a worker has disconnected.
    workers: Vec<Option<WorkerLink>>,
    /// Next event per worker. Workers without a pending event have no entry.
    heap: BinaryHeap<Reverse<(Instant, usize)>>,
    /// As of the last rate update.
    rate_per_worker: Option<f64>,
    /// The schedule cannot change before this time any more: the last request
    /// that was sent was due then, or an earlier change took effect.
    settled_until: Option<Instant>,
    /// When to look for requests again. In the past if some are left.
    next_round: Instant,
    /// Events that wait for the next round, because the channel is full. Always
    /// empty between rounds.
    held_back: Vec<(Instant, usize)>,
    stats: TimerStats,
    /// Requests that did not fit into the channel of their worker, for the log.
    drops: u64,
    permit: Option<SendPermit>,
    breaks: Breaks,
}

impl Timer {
    async fn run(&mut self, cmd_rx: &flume::Receiver<TimerCommand>) -> End {
        self.rebuild_heap();
        let mut commands_open = true;

        loop {
            if let Some(end) = self.handle_commands(cmd_rx.try_iter()) {
                return end;
            }

            let wait = self.next_wait(netanvil_clock::now());
            let sleep_until = match wait {
                Wait::Complete => return End::ScheduleComplete,
                Wait::Event(t) => {
                    let earliest = t.checked_sub(HANDOUT_LEAD).unwrap_or(t);
                    Some(earliest.max(self.next_round))
                }
                Wait::Idle(until) => until,
            };

            match wait_for_command(cmd_rx, sleep_until, &mut commands_open).await {
                Waited::Command(cmd) => {
                    let commands = std::iter::once(cmd).chain(cmd_rx.try_iter());
                    if let Some(end) = self.handle_commands(commands) {
                        return end;
                    }
                    continue;
                }
                // Idle without an end, and nobody left who could change the rate.
                Waited::Forever => return End::ScheduleComplete,
                Waited::Elapsed => {}
            }

            if let Wait::Event(_) = wait {
                if self.has_expired() {
                    return self.expire();
                }
                self.hand_out();
            }
        }
    }

    /// One round: hand out everything that is due within the lead. Gives up
    /// after a while, so that commands get their turn even if the schedule asks
    /// for more than this thread can do.
    fn hand_out(&mut self) {
        let start = netanvil_clock::now();
        self.next_round = start + ROUND;
        let expires = self.permit.as_ref().map(SendPermit::expires);
        let horizon = expires.map_or(start + HANDOUT_LEAD, |end| end.min(start + HANDOUT_LEAD));
        while let Some(&Reverse((t, _))) = self.heap.peek() {
            if t >= horizon {
                break;
            }
            let now = netanvil_clock::now();
            if now >= self.next_round || expires.is_some_and(|end| now >= end) {
                self.next_round = now;
                break;
            }
            self.dispatch_next(now, false);
        }
        self.heap.extend(self.held_back.drain(..).map(Reverse));
    }

    fn has_expired(&self) -> bool {
        self.permit.as_ref().is_some_and(SendPermit::has_expired)
    }

    fn expire(&mut self) -> End {
        self.drop_unsent();
        End::Expired
    }

    /// Count what was due until now, or until the permit expired, and has not been
    /// sent.
    fn drop_unsent(&mut self) {
        let end = self.permit.as_ref().map(SendPermit::expires);
        let now = netanvil_clock::now();
        self.drop_overdue(end.map_or(now, |end| end.min(now)));
    }

    fn next_wait(&self, now: Instant) -> Wait {
        if let Some(&Reverse((t, _))) = self.heap.peek() {
            return Wait::Event(t);
        }
        // Wait for the last schedule to end; `None` (no end) outranks any time.
        let mut latest: Option<Option<Instant>> = None;
        for (scheduler, worker) in self.schedulers.iter().zip(&self.workers) {
            if worker.is_none() {
                continue;
            }
            if let NextRequest::IdleUntil(until) = scheduler.peek() {
                if until.is_some_and(|u| u <= now) {
                    continue;
                }
                latest = Some(match (latest, until) {
                    (None, u) => u,
                    (Some(Some(a)), Some(b)) => Some(a.max(b)),
                    _ => None,
                });
            }
        }
        latest.map_or(Wait::Complete, Wait::Idle)
    }

    fn rebuild_heap(&mut self) {
        self.heap.clear();
        for i in 0..self.schedulers.len() {
            self.push_next(i);
        }
    }

    fn push_next(&mut self, worker: usize) {
        if self.workers[worker].is_none() {
            return;
        }
        if let NextRequest::At(t) = self.schedulers[worker].peek() {
            self.heap.push(Reverse((t, worker)));
        }
    }

    /// Carry out all commands that are waiting, in their order: a rate that was
    /// set before the stop has scheduled requests. Together, rate changes get as
    /// much time to catch up as one of them, or they would delay the others.
    fn handle_commands(&mut self, commands: impl Iterator<Item = TimerCommand>) -> Option<End> {
        let mut rate_deadline = None;
        for command in commands {
            let rate_deadline =
                *rate_deadline.get_or_insert_with(|| netanvil_clock::now() + RATE_FLUSH_TIMEOUT);
            if let Some(end) = self.handle_command(command, rate_deadline) {
                return Some(end);
            }
        }
        None
    }

    /// Change the rate as of `at`. What was due before follows from the old one,
    /// and so does what was sent before the timer heard of the change. To make up
    /// for that would mean silence for many of the new intervals after a large
    /// cut. All workers continue from the same time, so they still take turns.
    fn update_rate(&mut self, rps: f64, at: Instant, deadline: Instant) {
        let per_worker = rps / self.schedulers.len() as f64;
        tracing::debug!(total_rps = rps, per_worker, "rate update received");
        if !is_valid_rate(per_worker) {
            tracing::warn!(rps, "ignoring invalid request rate");
            return;
        }
        if self.rate_per_worker == Some(per_worker) {
            return;
        }
        // Other workers have got theirs up to `settled`. One whose channel is
        // full has not, and must not get other requests for the same time now.
        let now = netanvil_clock::now();
        let handed_out = self.settled_until.map(|t| t.min(now + HANDOUT_LEAD));
        self.flush_overdue(
            handed_out.map_or(at.min(now), |t| t.max(at.min(now))),
            deadline,
        );
        self.rate_per_worker = Some(per_worker);
        let from = self.settled_until.map_or(at, |settled| settled.max(at));
        self.settled_until = Some(from);
        for s in &mut self.schedulers {
            s.update_rate(per_worker, from);
        }
        // Pending events have moved.
        self.rebuild_heap();
    }

    fn handle_command(&mut self, cmd: TimerCommand, rate_deadline: Instant) -> Option<End> {
        match cmd {
            TimerCommand::UpdateRate { rps, at } => {
                self.update_rate(rps, at, rate_deadline);
                None
            }
            TimerCommand::UpdateTargets(targets) => {
                tracing::debug!(
                    count = targets.names().len(),
                    "forwarding target update to workers"
                );
                self.broadcast(|| WorkerControl::UpdateTargets(targets.clone()));
                None
            }
            TimerCommand::UpdateMetadata(headers) => {
                tracing::debug!(count = headers.len(), "forwarding header update to workers");
                self.broadcast(|| WorkerControl::UpdateMetadata(headers.clone()));
                None
            }
            TimerCommand::Stop { at } => {
                let now = netanvil_clock::now();
                self.flush_overdue(at.min(now), now + STOP_FLUSH_TIMEOUT);
                Some(End::Stopped)
            }
            TimerCommand::Abort => {
                self.drop_unsent();
                Some(End::Aborted)
            }
        }
    }

    /// Dispatch everything that was due before `until`. What cannot be dispatched
    /// before the deadline is counted as dropped.
    fn flush_overdue(&mut self, until: Instant, deadline: Instant) {
        while let Some(&Reverse((t, _))) = self.heap.peek() {
            if t >= until {
                return;
            }
            let now = netanvil_clock::now();
            if now >= deadline || self.has_expired() {
                break;
            }
            self.dispatch_next(now, true);
        }
        self.drop_overdue(until);
    }

    fn drop_overdue(&mut self, now: Instant) {
        // While no more requests are allowed, those that are due do not count.
        let counts = !self.permit.as_ref().is_some_and(SendPermit::is_used_up);
        let warmup_end = self.stats.measure_from.get().copied();
        let mut skipped = 0;
        // Also of workers that have ended: they can learn of an abort first.
        for (worker, scheduler) in self.schedulers.iter_mut().enumerate() {
            let warmup = warmup_end.map_or(0, |end| scheduler.skip_overdue(end.min(now)));
            let measured = scheduler.skip_overdue(now);
            if counts {
                self.stats.count_skipped(worker, [warmup, measured]);
                skipped += warmup + measured;
            }
        }
        self.rebuild_heap();
        if skipped > 0 {
            tracing::warn!(skipped, "too many overdue requests, dropping the rest");
        }
    }

    fn broadcast(&self, message: impl Fn() -> WorkerControl) {
        for worker in self.workers.iter().flatten() {
            // Fails only if the worker is gone, which its own exit reports.
            let _ = worker.control_tx.send(message());
        }
    }

    /// Send the event at the top of the heap and schedule its successor. If the
    /// channel is full, the worker has time until the request is due, unless this
    /// is the `last_chance`.
    fn dispatch_next(&mut self, now: Instant, last_chance: bool) {
        self.dispatch_top(now, last_chance);
        self.breaks.take_if_due();
    }

    fn dispatch_top(&mut self, now: Instant, last_chance: bool) {
        let Some(Reverse((intended_time, id))) = self.heap.pop() else {
            return;
        };
        let Some(worker) = &self.workers[id] else {
            return;
        };

        let counting = self.permit.as_ref().filter(|p| p.counts(intended_time));
        if let Some(permit) = counting.filter(|permit| !permit.take()) {
            // Not when it was due if that is over: a timer that is behind was
            // still sending then.
            permit.exceeded(intended_time.max(now));
            self.advance(id);
            return;
        }
        let give_back = || {
            if let Some(permit) = counting {
                permit.give_back(intended_time);
            }
        };

        match worker.fire_tx.try_send(ScheduledRequest {
            intended_time,
            sent_time: now,
        }) {
            Ok(()) => {
                self.stats.count_dispatched(id, 1, intended_time);
            }
            Err(flume::TrySendError::Full(_)) => {
                give_back();
                if intended_time > now && !last_chance {
                    self.held_back.push((intended_time, id));
                    return;
                }
                self.stats.count_drops(id, 1, intended_time);
                self.drops += 1;
                // Log at power-of-two intervals to avoid spamming the log
                // under sustained backpressure.
                if self.drops.is_power_of_two() {
                    tracing::warn!(
                        worker = id,
                        total_dropped = self.drops,
                        "backpressure: requests being dropped"
                    );
                }
            }
            Err(flume::TrySendError::Disconnected(_)) => {
                give_back();
                self.stats.count_drops(id, 1, intended_time);
                tracing::warn!(worker = id, "worker disconnected, no longer scheduling it");
                self.workers[id] = None;
            }
        }
        self.advance(id);
        self.note_end_of_permit();
    }

    /// The next event of this worker has been dealt with.
    fn advance(&mut self, worker: usize) {
        let due = self.schedulers[worker].next_request_time();
        self.settled_until = self.settled_until.max(due);
        self.push_next(worker);
    }

    /// If that was the last request that is allowed, tell when the next one
    /// would be due. The test can end before.
    fn note_end_of_permit(&self) {
        let Some(permit) = self.permit.as_ref().filter(|p| p.is_used_up()) else {
            return;
        };
        let now = netanvil_clock::now();
        permit.exceeded(match self.next_wait(now) {
            // Not before now, if the schedule is behind.
            Wait::Event(next) | Wait::Idle(Some(next)) => next.max(now),
            Wait::Idle(None) | Wait::Complete => now,
        });
    }
}

enum Waited {
    Command(TimerCommand),
    Elapsed,
    /// There is no deadline and no command can arrive any more.
    Forever,
}

/// Sleep until `deadline`, or until a command arrives.
async fn wait_for_command(
    cmd_rx: &flume::Receiver<TimerCommand>,
    deadline: Option<Instant>,
    commands_open: &mut bool,
) -> Waited {
    if deadline.is_some_and(|d| d <= netanvil_clock::now()) {
        // Behind, so there is nothing to wait for. On a simulated clock the
        // other threads are tasks of this one, and now get the time that this
        // one has used. A real clock is always where the thread is.
        netanvil_clock::catch_up().await;
        return Waited::Elapsed;
    }
    if *commands_open {
        let received = match deadline {
            Some(d) => owned::recv_deadline(cmd_rx, d).await,
            None => {
                let received = owned::recv(cmd_rx).await;
                received.map_err(|_| flume::RecvTimeoutError::Disconnected)
            }
        };
        match received {
            Ok(cmd) => return Waited::Command(cmd),
            Err(flume::RecvTimeoutError::Timeout) => return Waited::Elapsed,
            // An abandoned command channel would make every further wait
            // return at once, so fall back to plain sleeping from here on.
            Err(flume::RecvTimeoutError::Disconnected) => *commands_open = false,
        }
    }
    match deadline {
        Some(d) => {
            owned::sleep_until(d).await;
            Waited::Elapsed
        }
        None => Waited::Forever,
    }
}
