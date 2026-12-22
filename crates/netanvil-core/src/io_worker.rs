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

use std::any::Any;
use std::cell::Cell;
use std::future::{poll_fn, Future};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::pin::pin;
use std::rc::Rc;
use std::task::Poll;
use std::time::{Duration, Instant};

use netanvil_types::{
    EventRecorder, ExecutionError, ExecutionResult, MetricsCollector, MetricsSnapshot,
    RequestContext, RequestExecutor, RequestGenerator, RequestTransformer, ScheduledRequest,
    TimingBreakdown, WorkerControl,
};

use crate::in_flight::InFlightLimit;

/// Limits on one batch of requests started without giving way to the runtime.
/// The count matches how many tasks compio runs between polls for I/O.
const MAX_BATCH: usize = 61;
const MAX_BATCH_TIME: Duration = Duration::from_micros(50);

/// Results waiting for a generator that wants responses. More are dropped, to
/// bound memory if the generator is slower than the target.
const RESPONSE_CHANNEL_CAPACITY: usize = 1024;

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
    pub metrics_interval: Duration,
    /// How long to wait for outstanding requests after dispatch has stopped.
    /// Zero abandons them immediately.
    pub drain_timeout: Duration,
}

/// Run the I/O worker loop.
///
/// Receives fire events from the timer thread, generates/transforms/executes
/// requests, and reports metrics. The worker has no scheduler — timing is
/// entirely managed by the timer thread.
///
/// When dispatch stops, already dispatched requests are completed within the
/// drain timeout. Whatever is unfinished then is reported as abandoned in the
/// final snapshot: every dispatched request ends up as completed, as an
/// in-flight drop, or as abandoned.
///
/// A panic in the executor is recorded as an error of that request. A panic in
/// the generator or transformer unwinds out of this function.
pub async fn io_worker_loop<G, T, E, M>(
    config: IoWorkerConfig,
    generator: G,
    transformer: Rc<T>,
    executor: Rc<E>,
    metrics: Rc<M>,
    event_recorder: Rc<dyn EventRecorder>,
    in_flight_limit: Rc<InFlightLimit>,
) where
    G: RequestGenerator,
    T: RequestTransformer<Spec = G::Spec> + 'static,
    E: RequestExecutor<Spec = G::Spec> + 'static,
    M: MetricsCollector + 'static,
{
    let responses = generator
        .wants_responses()
        .then(|| flume::bounded(RESPONSE_CHANNEL_CAPACITY));
    let mut worker = Worker {
        core_id: config.core_id,
        generator,
        transformer,
        executor,
        metrics,
        event_recorder,
        limit: in_flight_limit,
        responses,
        unstarted: Rc::new(Cell::new(0)),
        request_seq: 0,
        window_drops: 0,
    };
    tracing::info!(core_id = config.core_id, "io worker starting");

    let mut inbox = Inbox::new(&config.fire_rx, &config.control_rx);
    let mut next_report = Instant::now() + config.metrics_interval;
    // Set once dispatch has stopped.
    let mut drain_deadline: Option<Instant> = None;

    loop {
        while let Some(message) = inbox.try_control() {
            match message {
                WorkerControl::Start { at } => {
                    // Discard the (empty) window that covers the setup time.
                    worker.metrics.recycle(worker.metrics.snapshot());
                    // Report slightly before the coordinator's tick, so that
                    // each tick sees the window that has just ended.
                    next_report = at + config.metrics_interval.mul_f64(0.9);
                }
                WorkerControl::UpdateTargets(targets) => worker.generator.update_targets(targets),
                WorkerControl::UpdateMetadata(headers) => {
                    worker.transformer.update_metadata(headers)
                }
                WorkerControl::Stop => {
                    // The timer thread sends this after its last request, so
                    // what is left to do is already in the channel.
                    inbox.requests_open = false;
                    drain_deadline.get_or_insert_with(|| Instant::now() + config.drain_timeout);
                }
                WorkerControl::Abort => drain_deadline = Some(Instant::now()),
            }
        }

        let now = Instant::now();
        if now >= next_report {
            while let Ok(spent) = config.recycle_rx.try_recv() {
                worker.metrics.recycle(spent);
            }
            let _ = config.metrics_tx.send(worker.snapshot());
            worker.event_recorder.flush();
            // Keep the cadence, but do not try to catch up on missed reports.
            next_report += config.metrics_interval;
            if next_report <= now {
                next_report = now + config.metrics_interval;
            }
        }

        if let Some(deadline) = drain_deadline {
            let drained = inbox.is_finished() && worker.limit.in_flight() == 0;
            if drained || now >= deadline {
                break;
            }
        }

        // Only take on more once everything started earlier has actually run.
        if worker.unstarted.get() == 0 {
            for _ in 0..MAX_BATCH {
                let Some(request) = inbox.try_request() else {
                    break;
                };
                worker.start_request(request);
                if now.elapsed() > MAX_BATCH_TIME {
                    break;
                }
            }
        }

        if inbox.has_request() {
            yield_now().await;
        } else {
            let wake_at = drain_deadline.map_or(next_report, |d| d.min(next_report));
            // Once no more requests can arrive, the last completion matters too.
            let limit = inbox.is_finished().then_some(&*worker.limit);
            inbox.wait(wake_at, limit).await;
        }
        if inbox.is_finished() {
            drain_deadline.get_or_insert_with(|| Instant::now() + config.drain_timeout);
        }
    }

    // Last chance for the generator to see the results of the final requests.
    worker.deliver_responses();
    worker.event_recorder.flush();

    let not_started = std::iter::from_fn(|| inbox.try_request()).count();
    let mut snapshot = worker.snapshot();
    snapshot.abandoned_requests = snapshot.in_flight_count + not_started as u64;
    if snapshot.abandoned_requests > 0 {
        tracing::warn!(
            core_id = config.core_id,
            in_flight = snapshot.in_flight_count,
            not_started,
            "exiting with unfinished requests"
        );
    }
    tracing::info!(
        core_id = config.core_id,
        request_seq = worker.request_seq,
        "io worker finished"
    );
    let _ = config.metrics_tx.send(snapshot);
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

    fn try_request(&mut self) -> Option<ScheduledRequest> {
        let pending = self.pending_request.take();
        pending.or_else(|| self.request_rx.try_recv().ok())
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
    /// reached, or nothing is in flight in `limit` any more.
    async fn wait(&mut self, until: Instant, limit: Option<&InFlightLimit>) {
        let mut request = pin!(self.request_rx.recv_async());
        let mut control = pin!(self.control_rx.recv_async());
        let mut timer = pin!(compio::time::sleep_until(until));

        poll_fn(|cx| {
            if self.requests_open {
                if let Poll::Ready(result) = request.as_mut().poll(cx) {
                    self.requests_open = result.is_ok();
                    self.pending_request = result.ok();
                    return Poll::Ready(());
                }
            }
            if self.control_open {
                if let Poll::Ready(result) = control.as_mut().poll(cx) {
                    self.control_open = result.is_ok();
                    self.pending_control = result.ok();
                    return Poll::Ready(());
                }
            }
            if limit.is_some_and(|l| l.poll_idle(cx).is_ready()) {
                return Poll::Ready(());
            }
            timer.as_mut().poll(cx)
        })
        .await
    }
}

struct Worker<G: RequestGenerator, T, E, M> {
    core_id: usize,
    generator: G,
    transformer: Rc<T>,
    executor: Rc<E>,
    metrics: Rc<M>,
    event_recorder: Rc<dyn EventRecorder>,
    limit: Rc<InFlightLimit>,
    /// Results for the generator's `on_response`, if it wants them.
    responses: Option<(
        flume::Sender<ExecutionResult>,
        flume::Receiver<ExecutionResult>,
    )>,
    /// Request tasks that have been spawned but not polled yet.
    unstarted: Rc<Cell<usize>>,
    request_seq: u64,
    /// In-flight drops since the last snapshot.
    window_drops: u64,
}

impl<G, T, E, M> Worker<G, T, E, M>
where
    G: RequestGenerator,
    T: RequestTransformer<Spec = G::Spec> + 'static,
    E: RequestExecutor<Spec = G::Spec> + 'static,
    M: MetricsCollector + 'static,
{
    /// Generate a request and spawn a task that executes and records it.
    fn start_request(&mut self, request: ScheduledRequest) {
        self.deliver_responses();

        // At the limit, drop instead of queueing. Counted separately from
        // fire channel drops, because the cause is a slow target.
        let Some(permit) = self.limit.try_acquire() else {
            self.window_drops += 1;
            return;
        };

        let dequeued = Instant::now();
        let mut context = RequestContext {
            request_id: self.core_id as u64 * 1_000_000_000 + self.request_seq,
            intended_time: request.intended_time,
            sent_time: request.sent_time,
            actual_time: dequeued,
            dispatch_time: dequeued, // stamped when the task starts
            core_id: self.core_id,
            is_sampled: false,
            session_id: None,
        };
        self.request_seq += 1;

        let spec = self.generator.generate(&context);
        let spec = self.transformer.transform(spec, &context);

        let executor = self.executor.clone();
        let metrics = self.metrics.clone();
        let event_recorder = self.event_recorder.clone();
        let response_tx = self.responses.as_ref().map(|(tx, _)| tx.clone());
        let unstarted = self.unstarted.clone();
        unstarted.set(unstarted.get() + 1);

        compio::runtime::spawn(async move {
            // First of all, so that the wait for the first poll is measured.
            context.dispatch_time = Instant::now();
            unstarted.set(unstarted.get() - 1);

            let execution = async { executor.execute(&spec, &context).await };
            let result = match catch_panic(execution).await {
                Ok(result) => result,
                Err(payload) => panicked_result(&context, &*payload),
            };
            metrics.record(&result);
            event_recorder.record(&result);
            if let Some(tx) = response_tx {
                let _ = tx.try_send(result); // drop on backpressure
            }
            drop(permit);
        })
        .detach();
    }

    /// Hand completed responses to the generator.
    fn deliver_responses(&mut self) {
        if let Some((_, rx)) = &self.responses {
            while let Ok(result) = rx.try_recv() {
                self.generator.on_response(&result);
            }
        }
    }

    /// Take the metrics of the current window, including in-flight data.
    fn snapshot(&mut self) -> MetricsSnapshot {
        let mut snapshot = self.metrics.snapshot();
        snapshot.in_flight_drops = std::mem::take(&mut self.window_drops);
        snapshot.in_flight_count = self.limit.in_flight() as u64;
        snapshot.in_flight_capacity = self.limit.capacity().unwrap_or(0) as u64;
        snapshot
    }
}

/// Let the runtime run other tasks and process I/O completions once.
///
/// `sleep(Duration::ZERO)` does not do this: compio completes it on the first
/// poll, without ever leaving the current task.
async fn yield_now() {
    let mut yielded = false;
    poll_fn(|cx| {
        if yielded {
            return Poll::Ready(());
        }
        yielded = true;
        cx.waker().wake_by_ref();
        Poll::Pending
    })
    .await
}

/// Await a future, returning the payload if it panics.
async fn catch_panic<F: Future>(future: F) -> Result<F::Output, Box<dyn Any + Send>> {
    let mut future = pin!(future);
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
        error: Some(ExecutionError::Other(format!(
            "request task panicked: {message}"
        ))),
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
