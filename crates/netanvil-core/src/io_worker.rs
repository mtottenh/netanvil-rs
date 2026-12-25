//! I/O worker loop for the N:M timer thread architecture.
//!
//! Each I/O worker runs on its own compio runtime thread. It receives
//! `ScheduledRequest` messages from the timer thread via a bounded channel
//! and executes requests. No scheduling logic — pure I/O execution.
//!
//! The loop and the request tasks share one thread, so the loop must never keep
//! it to itself. It starts requests in small batches and does not take more
//! from the channel until every task of the previous batch has run. A worker
//! that cannot keep up therefore leaves requests in the bounded channel, where
//! the timer thread drops and counts them, instead of piling up tasks that
//! never get to execute. Metrics are reported on a fixed cadence that depends
//! on neither the arrival of requests nor the absence of overload.
//!
//! Requests arrive before they are due. The worker starts each one by its own
//! clock, so nobody has to wake it at the right moment. Until then they stay in
//! the channel, all but the next one. See [`spin`](crate::spin) for how it waits.

use std::any::Any;
use std::cell::Cell;
use std::future::{poll_fn, Future};
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::pin::{pin, Pin};
use std::rc::Rc;
use std::task::Poll;
use std::time::{Duration, Instant};

use netanvil_types::target::Targets;
use netanvil_types::{
    ClientError, EventRecorder, ExecutionResult, MetricsCollector, MetricsSnapshot, RequestContext,
    RequestExecutor, RequestGenerator, RequestTransformer, TimingBreakdown,
};

use crate::command::{ScheduledRequest, WorkerControl};
use crate::handle::ThreadEvent;
use crate::in_flight::{InFlightLimit, OwnedPermit};
use crate::poller::Poller;
use crate::request_tasks::{Panic, RequestTasks};
use crate::sessions::{Completed, Sessions};
use crate::spin::Spin;
use crate::timer_thread::{SendPermit, HANDOUT_LEAD};

/// Limits on one batch of requests started without giving way to the runtime.
/// The time keeps running requests responsive. The count matches how many tasks
/// compio runs between polls for I/O, which gives the best peak throughput.
const MAX_BATCH: usize = 61;
const MAX_BATCH_TIME: Duration = Duration::from_micros(50);

/// PROTOTYPE: a gap that is long enough for one step of the garbage collector.
const IDLE_GAP: Duration = Duration::from_micros(200);

/// Results waiting for a generator that wants responses. More are dropped, to
/// bound memory if the generator is slower than the target.
const RESPONSE_CHANNEL_CAPACITY: usize = 1024;

/// How long cancelled requests get to release what they hold.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(1);

/// Turns of the event loop, 2ms apart, for the kernel to confirm that the
/// operations of dropped tasks have ended. An operation that is still pending
/// when the runtime is dropped leaks its file descriptor. One turn is enough for
/// those that merely wait; others may be carried out by a thread of the kernel.
const CLOSE_TURNS: u32 = 10;
const CLOSE_TURN: Duration = Duration::from_millis(2);

/// Infrastructure channels and config for an I/O worker.
pub struct IoWorkerConfig {
    /// Requests to execute. Disconnecting it ends the worker like
    /// [`WorkerControl::Stop`].
    pub fire_rx: flume::Receiver<ScheduledRequest>,
    pub control_rx: flume::Receiver<WorkerControl>,
    pub metrics_tx: flume::Sender<MetricsSnapshot>,
    /// Consumed snapshots coming back for buffer reuse.
    pub recycle_rx: flume::Receiver<MetricsSnapshot>,
    pub core_id: usize,
    /// How many workers the test runs, with core IDs `0..num_workers`. They
    /// take turns in the request ID space, so that IDs cannot collide.
    pub num_workers: usize,
    pub metrics_interval: Duration,
    /// How long to wait for outstanding requests after dispatch has stopped.
    /// Zero abandons them immediately.
    pub drain_timeout: Duration,
    /// The permit that the timer thread follows, to return what is not sent.
    pub permit: Option<SendPermit>,
    /// Whether the worker may poll shortly before a request is due, if it has the
    /// time. Only right if it has a CPU of its own.
    pub spin: bool,
    /// Told once the worker has all it needs, such as its open files.
    pub ready_tx: Option<flume::Sender<ThreadEvent>>,
}

/// Where a worker records its requests.
pub struct WorkerMetrics<M> {
    pub measured: Rc<M>,
    /// For requests scheduled before the `measure_from` of
    /// [`WorkerControl::Start`]. Without it, they count as measured.
    pub warmup: Option<Rc<M>>,
}

impl<M> WorkerMetrics<M> {
    pub fn without_warmup(collector: M) -> Self {
        Self {
            measured: Rc::new(collector),
            warmup: None,
        }
    }
}

/// Run the I/O worker loop.
///
/// Receives fire events from the timer thread, generates/transforms/executes
/// requests, and reports metrics. The worker has no scheduler — timing is
/// entirely managed by the timer thread.
///
/// When dispatch stops, already dispatched requests are completed within the
/// drain timeout, except for those that have been queued for too long after
/// [`WorkerControl::AbandonLate`]. Whatever is unfinished then is
/// reported as abandoned in the final snapshot: every dispatched request ends
/// up as completed, as an in-flight drop, or as abandoned.
///
/// A panic in the executor is recorded as an error of that request. A panic in
/// the generator, transformer, metrics collector or event recorder unwinds out
/// of this function, because the measurements would be incomplete.
///
/// Before returning, unfinished requests are cancelled and connections closed.
pub async fn io_worker_loop<G, T, E, M>(
    mut config: IoWorkerConfig,
    generator: G,
    transformer: Rc<T>,
    executor: Rc<E>,
    metrics: WorkerMetrics<M>,
    event_recorder: Rc<dyn EventRecorder>,
    in_flight_limit: Rc<InFlightLimit>,
) where
    G: RequestGenerator,
    T: RequestTransformer<Spec = G::Spec> + 'static,
    E: RequestExecutor<Spec = G::Spec> + 'static,
    M: MetricsCollector + 'static,
{
    let core_id = config.core_id;
    let responses = generator
        .wants_responses()
        .then(|| flume::bounded(RESPONSE_CHANNEL_CAPACITY));
    let tasks = Rc::new(RequestTasks::default());
    let sessions = generator.has_sessions().then(Sessions::new);
    let worker = Worker {
        sessions,
        delays: crate::sessions::new_delays(),
        parts: crate::sessions::Parts::new(),
        core_id,
        num_workers: config.num_workers,
        generator,
        transformer,
        executor,
        warming_up: metrics.warmup.is_some(),
        warmup: metrics.warmup.map(Phase::new),
        measured: Phase::new(metrics.measured),
        measure_from: None,
        event_recorder,
        limit: in_flight_limit.clone(),
        responses,
        tasks: tasks.clone(),
        send_permit: config.permit.clone(),
        request_seq: 0,
        spin: Spin::new(config.spin, Instant::now()),
        poller: Poller::new(),
    };
    if let Some(ready_tx) = config.ready_tx.take() {
        let _ = ready_tx.send(ThreadEvent::Ready);
    }
    tracing::info!(core_id, "io worker starting");
    // Drops the worker, and with it the executor, however it ends.
    let outcome = catch_panic(pin!(worker.run(config))).await;

    tasks.cancel_all();
    let cancelled =
        compio::time::timeout(CANCEL_TIMEOUT, poll_fn(|cx| in_flight_limit.poll_idle(cx)));
    if cancelled.await.is_err() {
        tracing::warn!(core_id, "cancelled requests did not end in time");
    }
    end_background_tasks().await;

    if let Err(payload) = outcome {
        resume_unwind(payload);
    }
}

/// Wait until the tasks that the executor has cancelled or told to end are gone,
/// along with their operations: those that read in the background, or close a
/// connection.
async fn end_background_tasks() {
    for _ in 0..CLOSE_TURNS {
        // The runtime runs a few tasks per turn, in the order in which they were
        // woken, and drops cancelled ones when it is their turn. So once this one
        // has run, all of them are gone, be it thousands. That takes as long as it
        // takes: giving up would leave their sockets open, and nothing in the
        // queue can keep this one waiting forever.
        let _ = compio::runtime::spawn(async {}).await;
        // Tasks that were cancelled by the end of those are next.
        compio::time::sleep(CLOSE_TURN).await;
    }
}

/// The two channels a worker listens to.
///
/// A closed channel is remembered, since polling it again would complete
/// immediately. Messages that ended a `wait` are kept until they are taken.
struct Inbox<'a> {
    request_rx: &'a flume::Receiver<ScheduledRequest>,
    control_rx: &'a flume::Receiver<WorkerControl>,
    /// Whether more requests can arrive.
    requests_open: bool,
    control_open: bool,
    pending_request: Option<ScheduledRequest>,
    pending_control: Option<WorkerControl>,
}

impl<'a> Inbox<'a> {
    fn new(
        request_rx: &'a flume::Receiver<ScheduledRequest>,
        control_rx: &'a flume::Receiver<WorkerControl>,
    ) -> Self {
        Self {
            request_rx,
            control_rx,
            requests_open: true,
            control_open: true,
            pending_request: None,
            pending_control: None,
        }
    }

    /// Take the next request, due or not.
    fn try_request(&mut self) -> Option<ScheduledRequest> {
        let pending = self.pending_request.take();
        pending.or_else(|| self.request_rx.try_recv().ok())
    }

    /// Take the next request if it is due. `clock` is a time in the past, and
    /// brought up to date if that makes a difference.
    fn try_due(&mut self, clock: &mut Instant) -> Option<ScheduledRequest> {
        let due = self.next_due()?;
        if due > *clock {
            *clock = Instant::now();
        }
        (due <= *clock).then(|| self.try_request())?
    }

    /// When the next request is due, if there is one. Later requests are due
    /// later: they come in the order of the schedule.
    fn next_due(&mut self) -> Option<Instant> {
        self.pending_request = self.try_request();
        self.pending_request.as_ref().map(|r| r.intended_time)
    }

    fn try_control(&mut self) -> Option<WorkerControl> {
        let pending = self.pending_control.take();
        pending.or_else(|| self.control_rx.try_recv().ok())
    }

    fn has_request(&self) -> bool {
        self.pending_request.is_some() || !self.request_rx.is_empty()
    }

    /// Whether all requests have been taken and no more can arrive.
    fn is_finished(&self) -> bool {
        !self.requests_open && !self.has_request()
    }

    /// Sleep until a message arrives, a channel closes, the given time is
    /// reached, a task fails, or nothing is in flight in `limit` any more. While
    /// a request is waiting for its time, others do not matter.
    ///
    /// Returns whether the time was the reason.
    async fn wait<R: 'static>(
        &mut self,
        until: Instant,
        limit: Option<&InFlightLimit>,
        tasks: &RequestTasks<R>,
        completed: Option<&Completed>,
    ) -> bool {
        let mut request = pin!(self.request_rx.recv_async());
        let mut control = pin!(self.control_rx.recv_async());
        let mut timer = pin!(compio::time::sleep_until(until));

        poll_fn(|cx| {
            if self.requests_open && self.pending_request.is_none() {
                if let Poll::Ready(result) = request.as_mut().poll(cx) {
                    self.requests_open = result.is_ok();
                    self.pending_request = result.ok();
                    return Poll::Ready(false);
                }
            }
            if self.control_open {
                if let Poll::Ready(result) = control.as_mut().poll(cx) {
                    self.control_open = result.is_ok();
                    self.pending_control = result.ok();
                    return Poll::Ready(false);
                }
            }
            if tasks.poll_failed(cx).is_ready() || limit.is_some_and(|l| l.poll_idle(cx).is_ready())
            {
                return Poll::Ready(false);
            }
            if completed.is_some_and(|c| c.poll_any(cx).is_ready()) {
                return Poll::Ready(false);
            }
            timer.as_mut().poll(cx).map(|()| true)
        })
        .await
    }
}

/// Requests of either the warmup or the measured part of the test.
struct Phase<M> {
    metrics: Rc<M>,
    /// Requests that were started but not recorded yet.
    outstanding: Rc<Cell<u64>>,
    /// In-flight drops since the last snapshot.
    drops: u64,
    /// When the latest request since the last snapshot was started.
    last_start: Option<Instant>,
}

impl<M> Phase<M> {
    fn new(metrics: Rc<M>) -> Self {
        Self {
            metrics,
            outstanding: Rc::new(Cell::new(0)),
            drops: 0,
            last_start: None,
        }
    }
}

/// A request on its way through its task.
struct Request<S, E, M> {
    spec: S,
    context: RequestContext,
    executor: Rc<E>,
    metrics: Rc<M>,
    /// The count of its phase.
    outstanding: Rc<Cell<u64>>,
    event_recorder: Rc<dyn EventRecorder>,
    response_tx: Option<flume::Sender<ExecutionResult>>,
    session: Option<(u32, Rc<Completed>)>,
    delays: Option<Rc<std::cell::RefCell<hdrhistogram::Histogram<u64>>>>,
    /// Its place in the in-flight limit.
    permit: OwnedPermit,
}

impl<S, E, M> Request<S, E, M>
where
    E: RequestExecutor<Spec = S>,
    M: MetricsCollector,
{
    /// Not an `async fn`, because that would store the request twice.
    #[allow(clippy::manual_async_fn)]
    fn run(mut self) -> impl Future<Output = Result<(), Panic>> {
        async move {
            // First of all, so that the wait for the first poll is measured.
            self.context.dispatch_time = Instant::now();

            let execution = async { self.executor.execute(&self.spec, &self.context).await };
            let result = match catch_panic(pin!(execution)).await {
                Ok(result) => result,
                Err(payload) => panicked_result(&self.context, &*payload),
            };
            // Unwind safety: a failure here ends the worker.
            catch_unwind(AssertUnwindSafe(|| {
                self.metrics.record(&result);
                self.event_recorder.record(&result);
            }))?;
            self.outstanding.set(self.outstanding.get() - 1);
            if let Some(delays) = &self.delays {
                let delay = result.dispatch_time - result.intended_time;
                delays.borrow_mut().saturating_record(delay.as_nanos() as u64);
            }
            if let Some((slot, completed)) = &self.session {
                completed.push(*slot, result);
            } else if let Some(tx) = &self.response_tx {
                let _ = tx.try_send(result); // drop on backpressure
            }
            drop(self.permit);
            Ok(())
        }
    }
}

struct Worker<G: RequestGenerator, T, E, M> {
    core_id: usize,
    num_workers: usize,
    generator: G,
    transformer: Rc<T>,
    executor: Rc<E>,
    /// Kept after the warmup, for its requests that are still running.
    warmup: Option<Phase<M>>,
    measured: Phase<M>,
    warming_up: bool,
    /// Known once the test starts.
    measure_from: Option<Instant>,
    event_recorder: Rc<dyn EventRecorder>,
    limit: Rc<InFlightLimit>,
    /// Results for the generator's `on_response`, if it wants them.
    responses: Option<(
        flume::Sender<ExecutionResult>,
        flume::Receiver<ExecutionResult>,
    )>,
    tasks: Rc<RequestTasks<Request<G::Spec, E, M>>>,
    send_permit: Option<SendPermit>,
    request_seq: u64,
    spin: Spin,
    poller: Poller,
    sessions: Option<Sessions<G::Spec>>,
    delays: Option<Rc<std::cell::RefCell<hdrhistogram::Histogram<u64>>>>,
    parts: crate::sessions::Parts,
}

impl<G, T, E, M> Worker<G, T, E, M>
where
    G: RequestGenerator,
    T: RequestTransformer<Spec = G::Spec> + 'static,
    E: RequestExecutor<Spec = G::Spec> + 'static,
    M: MetricsCollector + 'static,
{
    async fn run(mut self, config: IoWorkerConfig) {
        let mut inbox = Inbox::new(&config.fire_rx, &config.control_rx);
        let mut next_report = Instant::now() + config.metrics_interval;
        // Set once dispatch has stopped.
        let mut drain_deadline: Option<Instant> = None;
        let mut abandon_late = false;
        // Requests that were never started: of the warmup, and measured.
        let mut unstarted = [0, 0];
        let mut aborted = false;
        // Not passed on to the executor yet.
        let mut new_targets: Option<Targets> = None;

        loop {
            if let Some(payload) = self.tasks.take_failure() {
                resume_unwind(payload);
            }

            while let Some(message) = inbox.try_control() {
                match message {
                    WorkerControl::Start { at, measure_from } => {
                        self.measure_from = Some(measure_from);
                        // Discard the (empty) window that covers the setup time.
                        for phase in self.warmup.iter().chain([&self.measured]) {
                            phase.metrics.recycle(phase.metrics.snapshot());
                        }
                        // Report slightly before the coordinator's tick, so that
                        // each tick sees the window that has just ended.
                        next_report = at + config.metrics_interval.mul_f64(0.9);
                    }
                    WorkerControl::UpdateTargets(targets) => {
                        new_targets = Some(targets.clone());
                        self.generator.update_targets(targets);
                    }
                    WorkerControl::UpdateMetadata(headers) => {
                        self.transformer.update_metadata(headers)
                    }
                    WorkerControl::AbandonLate => abandon_late = true,
                    WorkerControl::Stop { at } => {
                        // The timer thread sends this after its last request, so
                        // what is left to do is already in the channel.
                        inbox.requests_open = false;
                        // The last ones may not be due yet. They count, so they
                        // have to be sent, however short the timeout is.
                        let last_due = Instant::now().max(at + HANDOUT_LEAD);
                        drain_deadline.get_or_insert(last_due + config.drain_timeout);
                        // Prototype: sessions that pause are cut off.
                        if let Some(sessions) = &mut self.sessions {
                            sessions.stop();
                        }
                    }
                    WorkerControl::Abort => {
                        drain_deadline = Some(Instant::now());
                        aborted = true;
                    }
                }
            }

            if abandon_late {
                let late = Instant::now() - HANDOUT_LEAD;
                while inbox.next_due().is_some_and(|due| due < late) {
                    self.abandon_next(&mut inbox, &mut unstarted);
                }
            }

            let now = Instant::now();
            let warmup_ends = self.warming_up && self.measure_from.is_some_and(|t| now >= t);
            if now >= next_report || warmup_ends {
                while let Ok(spent) = config.recycle_rx.try_recv() {
                    self.recycle(spent);
                }
                self.event_recorder.flush();
                self.report(&config.metrics_tx, [0, 0]);
                if warmup_ends {
                    // Shared by both collectors.
                    self.measured.metrics.forget_outstanding();
                    self.warming_up = false;
                }
            }
            if now >= next_report {
                // Keep the cadence, but do not try to catch up on missed reports.
                next_report += config.metrics_interval;
                if next_report <= now {
                    next_report = now + config.metrics_interval;
                }
            }

            if let Some(deadline) = drain_deadline {
                let drained = inbox.is_finished() && self.limit.in_flight() == 0;
                if drained || now >= deadline {
                    break;
                }
            }

            // Only take on more once everything started earlier has actually run.
            if self.tasks.all_started() {
                // Until then, a request to an old target could still make the
                // executor open a connection to it, and keep that.
                if let Some(targets) = new_targets.take() {
                    self.executor.update_targets(&targets);
                }
                let mut clock = now;
                for _ in 0..MAX_BATCH {
                    if let Some(sessions) = &mut self.sessions {
                        // The oldest first, whatever it is: a response, whose
                        // next step can be due from its completion on, a later
                        // step, or a new session.
                        let step = sessions.next_due();
                        let start = inbox.next_due();
                        let earliest = step.into_iter().chain(start).min();
                        if let Some(completed) = sessions.completed.oldest() {
                            if earliest.is_none_or(|due| completed <= due) {
                                let t = self.parts.begin();
                                self.continue_session(drain_deadline.is_some());
                                self.parts.end("resume", t);
                                if now.elapsed() > MAX_BATCH_TIME {
                                    break;
                                }
                                continue;
                            }
                        }
                        if let Some(due) = step.filter(|s| start.is_none_or(|start| *s <= start)) {
                            if due > clock {
                                clock = Instant::now();
                            }
                            if due > clock {
                                break;
                            }
                            let (due, slot) = sessions.take_next().unwrap();
                            let t = self.parts.begin();
                            self.start_step(slot, due);
                            self.parts.end("start step", t);
                            if now.elapsed() > MAX_BATCH_TIME {
                                break;
                            }
                            continue;
                        }
                    }
                    let Some(request) = inbox.try_due(&mut clock) else {
                        break;
                    };
                    let t = self.parts.begin();
                    if self.sessions.is_some() {
                        self.start_session(request);
                        self.parts.end("start session", t);
                    } else {
                        self.start_request(request);
                        self.parts.end("start request", t);
                    }
                    if now.elapsed() > MAX_BATCH_TIME {
                        break;
                    }
                }
            }

            let mut next_due = inbox.next_due();
            let now = Instant::now();
            if let Some(sessions) = &self.sessions {
                next_due = next_due.into_iter().chain(sessions.next_due()).min();
                // Work that can wait, in a gap that is long enough.
                let free = next_due.is_none_or(|due| due > now + IDLE_GAP);
                let t = self.parts.begin();
                if free && self.generator.idle() {
                    self.parts.end("collect in gap", t);
                    self.poller.poll().await;
                    continue;
                }
            }
            let get_ready_at = next_due.map(|due| self.spin.wake_for(due, now));
            if new_targets.is_some() || next_due.is_some_and(|due| due <= now) {
                let t = self.parts.begin();
                self.poller.poll().await;
                self.parts.end("poll when late", t);
            } else if let Some(due) = next_due.filter(|_| get_ready_at <= Some(now)) {
                let poll = self.poller.poll();
                let t = self.parts.begin();
                self.spin.turn(due, now, poll).await;
                self.parts.end("poll while spinning", t);
            } else {
                let warmup_end = self.measure_from.filter(|_| self.warming_up);
                let wake_at = [drain_deadline, warmup_end, get_ready_at]
                    .into_iter()
                    .flatten()
                    .fold(next_report, Instant::min);
                // Once no more requests can arrive, the last completion matters too.
                let limit = inbox.is_finished().then_some(&*self.limit);
                let completed = self.sessions.as_ref().map(|s| s.completed.clone());
                if inbox
                    .wait(wake_at, limit, &self.tasks, completed.as_deref())
                    .await
                {
                    self.spin.woke_up(wake_at, Instant::now());
                    self.parts.end("woke up late by", Some(wake_at));
                }
            }
            if inbox.is_finished() {
                drain_deadline.get_or_insert_with(|| Instant::now() + config.drain_timeout);
            }
        }

        if let Some(sessions) = &self.sessions {
            sessions.print(self.core_id);
        }
        self.parts.print(self.core_id);
        self.parts.print_trace(self.core_id);
        if let Some(delays) = &self.delays {
            crate::sessions::print_delays(self.core_id, "all requests", &delays.borrow());
        }
        // Last chance for the generator to see the results of the final requests.
        self.deliver_responses();
        // Nothing else has to run on this thread any more, so it may wait.
        self.event_recorder.finish();

        while self.abandon_next(&mut inbox, &mut unstarted) {}
        let abandoned = [
            self.outstanding(true) + unstarted[0],
            self.outstanding(false) + unstarted[1],
        ];
        if abandoned != [0, 0] {
            tracing::warn!(
                core_id = self.core_id,
                in_flight = self.limit.in_flight(),
                warmup = abandoned[0],
                measured = abandoned[1],
                "exiting with unfinished requests"
            );
        }
        tracing::info!(
            core_id = self.core_id,
            request_seq = self.request_seq,
            "io worker finished"
        );
        // A message is lost if its reply did not come for the whole drain
        // timeout. Without a drain, it may just have been sent.
        if !aborted && !config.drain_timeout.is_zero() {
            self.measured.metrics.flush_outstanding();
        }
        // The last snapshot: whatever is still outstanding is final now.
        self.report(&config.metrics_tx, abandoned);
    }

    /// Count the next request without starting it, if there is one.
    fn abandon_next(&self, inbox: &mut Inbox, unstarted: &mut [u64; 2]) -> bool {
        let next = inbox.try_request();
        if let Some(request) = &next {
            unstarted[usize::from(!self.is_warmup(request))] += 1;
        }
        next.is_some()
    }

    /// Whether the request belongs to the warmup. That depends on when it was
    /// due, not on when it completes, so slow requests are neither left out of
    /// the results nor moved into them.
    fn is_warmup(&self, request: &ScheduledRequest) -> bool {
        self.warmup.is_some() && self.measure_from.is_some_and(|t| request.intended_time < t)
    }

    /// PROTOTYPE: ask the session with the oldest response for its next step.
    fn continue_session(&mut self, stopped: bool) {
        let Some(sessions) = &mut self.sessions else {
            return;
        };
        let Some((slot, result)) = sessions.completed.pop() else {
            return;
        };
        let begin = Instant::now();
        let completed_at = result.dispatch_time + result.timing.total;
        let first = sessions.session(slot).steps == 1;
        let delay = result.dispatch_time - result.intended_time;
        // Only of requests that were due after the warm-up.
        let measured = self.measure_from.is_none_or(|t| result.intended_time >= t);
        if measured {
            sessions.delays[usize::from(!first)].saturating_record(delay.as_nanos() as u64);
        }
        sessions.note_delay(result.dispatch_time, delay);
        if stopped {
            return;
        }
        match self.generator.session_respond(slot, &result) {
            Ok(next) => sessions.plan(slot, completed_at, next),
            Err(error) => {
                self.measured.metrics.record_generator_error(&error);
                self.generator.session_end(slot);
                self.executor.session_ended(sessions.session(slot).id);
                sessions.end(slot, completed_at, false);
            }
        }
        let time = begin.elapsed();
        if measured {
            sessions.resumed.0 += 1;
            sessions.resumed.1 += time;
            sessions.longest_resume = sessions.longest_resume.max(time);
        }
    }

    fn start_session(&mut self, request: ScheduledRequest) {
        let id = self.request_seq * self.num_workers as u64 + self.core_id as u64;
        self.request_seq += 1;
        let sessions = self.sessions.as_mut().unwrap();
        let slot = sessions.add(id, request.intended_time);
        match self.generator.session_start(slot, id) {
            Ok(next) => sessions.plan(slot, request.intended_time, next),
            Err(error) => {
                self.measured.metrics.record_generator_error(&error);
                self.generator.session_end(slot);
                sessions.end(slot, request.intended_time, false);
            }
        }
    }

    fn start_step(&mut self, slot: u32, due: Instant) {
        let request = ScheduledRequest {
            intended_time: due,
            sent_time: due,
        };
        let is_warmup = self.is_warmup(&request);
        let sessions = self.sessions.as_mut().unwrap();
        let session = sessions.session(slot);
        let id = session.id;
        let Some(spec) = session.next.take() else {
            self.generator.session_end(slot);
            self.executor.session_ended(id);
            sessions.end(slot, due, true);
            return;
        };
        session.steps += 1;
        let phase = match &mut self.warmup {
            Some(warmup) if is_warmup => warmup,
            _ => &mut self.measured,
        };
        let Some(permit) = self.limit.try_acquire() else {
            phase.drops += 1;
            self.executor.in_flight_limit_reached();
            self.generator.session_end(slot);
            self.executor.session_ended(id);
            sessions.end(slot, due, false);
            return;
        };
        let metrics = phase.metrics.clone();
        let outstanding = phase.outstanding.clone();
        let dequeued = Instant::now();
        let context = RequestContext {
            request_id: self.request_seq * self.num_workers as u64 + self.core_id as u64,
            intended_time: due,
            sent_time: due,
            actual_time: dequeued,
            dispatch_time: dequeued,
            core_id: self.core_id,
            is_sampled: false,
            session_id: Some(id),
        };
        self.request_seq += 1;
        phase.last_start = Some(dequeued);
        outstanding.set(outstanding.get() + 1);
        let spec = self.transformer.transform(spec, &context);
        let completed = sessions.completed.clone();
        let request = Request {
            spec,
            context,
            executor: self.executor.clone(),
            metrics,
            outstanding,
            event_recorder: self.event_recorder.clone(),
            response_tx: None,
            session: Some((slot, completed)),
            delays: self.delays.clone().filter(|_| !is_warmup),
            permit,
        };
        self.tasks.start(request, Request::run);
    }

    /// Generate a request and spawn a task that executes and records it.
    fn start_request(&mut self, request: ScheduledRequest) {
        self.deliver_responses();

        // At the limit, drop instead of queueing. Counted separately from
        // fire channel drops, because the cause is a slow target.
        let is_warmup = self.is_warmup(&request);
        let phase = match &mut self.warmup {
            Some(warmup) if is_warmup => warmup,
            _ => &mut self.measured,
        };
        let Some(permit) = self.limit.try_acquire() else {
            phase.drops += 1;
            self.executor.in_flight_limit_reached();
            self.not_sent(&request);
            return;
        };
        let metrics = phase.metrics.clone();
        let outstanding = phase.outstanding.clone();

        let dequeued = Instant::now();
        let context = RequestContext {
            // Interleaved rather than a range per core: any number of requests
            // stays unique, and IDs stay small enough for scripts that hold
            // them in a double.
            request_id: self.request_seq * self.num_workers as u64 + self.core_id as u64,
            intended_time: request.intended_time,
            sent_time: request.sent_time,
            actual_time: dequeued,
            dispatch_time: dequeued, // stamped when the task starts
            core_id: self.core_id,
            is_sampled: false,
            session_id: None,
        };
        self.request_seq += 1;

        let spec = match self.generator.generate(&context) {
            Ok(spec) => spec,
            Err(error) => {
                // Nothing to send; dropping the permit frees the slot.
                metrics.record_generator_error(&error);
                self.not_sent(&request);
                return;
            }
        };
        phase.last_start = Some(dequeued);
        outstanding.set(outstanding.get() + 1);
        let spec = self.transformer.transform(spec, &context);

        let request = Request {
            spec,
            context,
            executor: self.executor.clone(),
            metrics,
            outstanding,
            event_recorder: self.event_recorder.clone(),
            response_tx: self.responses.as_ref().map(|(tx, _)| tx.clone()),
            session: None,
            delays: self.delays.clone().filter(|_| !is_warmup),
            permit,
        };
        self.tasks.start(request, Request::run);
    }

    fn not_sent(&self, request: &ScheduledRequest) {
        if let Some(permit) = &self.send_permit {
            permit.give_back(request.intended_time);
        }
    }

    /// Hand completed responses to the generator.
    fn deliver_responses(&mut self) {
        if let Some((_, rx)) = &self.responses {
            while let Ok(result) = rx.try_recv() {
                self.generator.on_response(&result);
            }
        }
    }

    fn outstanding(&self, warmup: bool) -> u64 {
        let phase = if warmup {
            self.warmup.as_ref()
        } else {
            Some(&self.measured)
        };
        phase.map_or(0, |p| p.outstanding.get())
    }

    fn recycle(&self, spent: MetricsSnapshot) {
        let phase = match &self.warmup {
            Some(warmup) if spent.warmup => warmup,
            _ => &self.measured,
        };
        phase.metrics.recycle(spent);
    }

    /// Send the metrics of the current window. `abandoned` has the number of
    /// abandoned requests of the warmup and of the measured part.
    fn report(&mut self, tx: &flume::Sender<MetricsSnapshot>, abandoned: [u64; 2]) {
        // Connection health and packet counters are not tied to requests, so
        // the first snapshot takes them all: that of the current phase.
        let order = if self.warming_up {
            [true, false]
        } else {
            [false, true]
        };
        for warmup in order {
            let phase = if warmup {
                self.warmup.as_mut()
            } else {
                Some(&mut self.measured)
            };
            let Some(phase) = phase else { continue };
            let mut snapshot = phase.metrics.snapshot();
            snapshot.counts.in_flight_drops = std::mem::take(&mut phase.drops);
            snapshot.last_start = phase.last_start.take();
            snapshot.in_flight_count = self.limit.in_flight() as u64;
            snapshot.in_flight_capacity = self.limit.capacity().unwrap_or(0) as u64;
            snapshot.abandoned_requests = abandoned[usize::from(!warmup)];
            snapshot.warmup = warmup;
            if warmup == self.warming_up {
                snapshot.spin_ns = self.spin.take_spent().as_nanos() as u64;
                let window = snapshot.window_end - snapshot.window_start;
                snapshot.worker_ns = window.as_nanos() as u64;
            }
            if !warmup {
                // The event log covers the warmup, too.
                snapshot.counts.event_log_drops = self.event_recorder.take_lost();
            }
            // Fails only if nobody is interested in the results any more.
            let _ = tx.send(snapshot);
        }
    }
}

/// Await a future, returning the payload if it panics.
///
/// Takes a reference, because an `async fn` stores its arguments twice, and
/// this one would double the size of every request task.
async fn catch_panic<F: Future>(mut future: Pin<&mut F>) -> Result<F::Output, Panic> {
    poll_fn(|cx| {
        // Unwind safety: the future is not polled again after a panic. State it
        // shares with other requests is behind `RefCell`s, whose guards are
        // released by unwinding.
        match catch_unwind(AssertUnwindSafe(|| future.as_mut().poll(cx))) {
            Ok(poll) => poll.map(Ok),
            Err(payload) => Poll::Ready(Err(payload)),
        }
    })
    .await
}

fn panicked_result(context: &RequestContext, payload: &(dyn Any + Send)) -> ExecutionResult {
    let message = panic_message(payload);
    tracing::error!(
        request_id = context.request_id,
        message,
        "request task panicked"
    );
    ExecutionResult {
        request_id: context.request_id,
        intended_time: context.intended_time,
        sent_time: context.sent_time,
        actual_time: context.actual_time,
        dispatch_time: context.dispatch_time,
        timing: TimingBreakdown {
            total: context.dispatch_time.elapsed(),
            ..Default::default()
        },
        status: None,
        bytes_sent: 0,
        response_size: 0,
        error: Some(ClientError::Panicked(message.into()).into()),
        response_headers: None,
        response_body: None,
    }
}

/// The text of a panic, if it has one.
pub(crate) fn panic_message(payload: &(dyn Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("panic without message")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Takes as long to drop as a socket does on a busy machine.
    struct Slow(#[allow(dead_code)] Rc<()>);

    impl Drop for Slow {
        fn drop(&mut self) {
            let start = Instant::now();
            while start.elapsed() < Duration::from_micros(50) {}
        }
    }

    /// A task that waits forever, and owns `held` until it is dropped.
    fn waiting(held: impl Sized + 'static) -> compio::runtime::JoinHandle<()> {
        compio::runtime::spawn(async move {
            let _held = held;
            std::future::pending().await
        })
    }

    #[compio::test]
    async fn waits_for_every_cancelled_task_to_be_dropped() {
        let alive = Rc::new(());
        let slow = || Slow(alive.clone());
        let tasks: Vec<_> = (0..2000).map(|_| waiting(slow())).collect();
        // One that ends another when it ends.
        let nested = waiting(waiting(slow()));
        compio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(Rc::strong_count(&alive), 2002);

        drop((tasks, nested));
        end_background_tasks().await;
        assert_eq!(Rc::strong_count(&alive), 1);
    }
}
