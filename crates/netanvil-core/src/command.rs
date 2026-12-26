//! Messages exchanged between the control API, the coordinator, the timer
//! thread and the I/O workers.

use std::time::Instant;

use netanvil_types::target::Targets;
use netanvil_types::{ControllerView, HoldCommand};

/// Commands sent from the control API to the coordinator via channel.
#[derive(Debug, Clone)]
pub enum WorkerCommand {
    /// Replace the target URL list mid-test.
    UpdateTargets(Targets),
    /// Replace the header list mid-test.
    UpdateMetadata(Vec<(String, String)>),
    /// Stop sending, and wait for the requests in flight until the drain timeout.
    /// Has no effect if that has already begun, so it can be repeated.
    Stop,
    /// The load has come to its end elsewhere, for example at the leader. Like
    /// [`Self::Stop`], but nothing is cut off: workers that are behind still send
    /// everything that was due before, and nothing is missing in the result.
    EndLoad,
    /// End the test without waiting for anything, even if it is only waiting for
    /// the requests in flight. They are reported as abandoned.
    StopNow,
    /// Hold or release the rate (coordinator-level override).
    Hold(HoldCommand),
    /// Update controller parameters. Response sent on the oneshot.
    ControllerUpdate {
        action: String,
        params: serde_json::Value,
        response_tx: flume::Sender<Result<serde_json::Value, String>>,
    },
    /// Request controller introspection info. Response sent on the oneshot.
    ControllerInfo {
        response_tx: flume::Sender<ControllerView>,
    },
    /// The same for somebody who asks again and again, without all steps of a long
    /// schedule.
    ControllerInBrief {
        response_tx: flume::Sender<ControllerView>,
    },
}

/// Commands sent from coordinator to the timer thread.
///
/// The timer thread acts as a command multiplexer: rate commands are
/// processed locally (distributed to per-worker schedulers), while
/// target/header/stop commands are forwarded to I/O workers as [`WorkerControl`].
#[derive(Debug, Clone)]
pub enum TimerCommand {
    /// Change the total rate, which the timer thread distributes to its schedulers.
    UpdateRate {
        rps: f64,
        /// When it was decided. However late the timer gets to it, the schedule
        /// changes at this time, so that no request goes missing. Only what was
        /// sent already stays as it is: if a request was due later, the rate
        /// changes from there on.
        at: std::time::Instant,
    },
    /// Forward target URL updates to I/O workers.
    UpdateTargets(Targets),
    /// Forward header updates to I/O workers.
    UpdateMetadata(Vec<(String, String)>),
    /// Dispatch what was due before `at`, then exit. Workers finish what is in
    /// flight.
    Stop {
        /// When it was decided. A timer that is late does not send what would
        /// have been due since.
        at: std::time::Instant,
    },
    /// Stop dispatching and exit. Workers exit without waiting for anything.
    Abort,
}

/// Tells an I/O worker to execute one request now.
///
/// Sent by the timer thread through a bounded per-worker channel, one per
/// request. Everything else goes through [`WorkerControl`].
#[derive(Debug, Clone, Copy)]
pub struct ScheduledRequest {
    /// When the schedule wanted this request to be sent.
    pub intended_time: std::time::Instant,
    /// When the timer thread dispatched it.
    pub sent_time: std::time::Instant,
}

/// Control messages for an I/O worker.
///
/// These use their own unbounded channel, so they neither wait behind queued
/// fire events nor block the timer thread when a worker is overloaded.
#[derive(Debug, Clone)]
pub enum WorkerControl {
    /// All workers are ready and the schedule starts at `at`. Requests scheduled
    /// before `measure_from` are warmup and reported separately.
    Start {
        at: std::time::Instant,
        measure_from: std::time::Instant,
    },
    /// Replace the target URL list.
    UpdateTargets(Targets),
    /// Replace the header list.
    UpdateMetadata(Vec<(String, String)>),
    /// Somebody wants the test to end now: from here on, abandon requests that
    /// would start late by more than the time by which they are handed out early.
    /// A worker that is on time still sends what it has been given, and one that
    /// is behind does not work off its queue. [`Self::Stop`] follows.
    AbandonLate,
    /// No more requests will be dispatched: finish the outstanding ones
    /// within the drain timeout, then exit. `at` is the current time of the sender.
    /// A worker may only get to this much later.
    Stop { at: Instant },
    /// Exit now, abandoning outstanding requests.
    Abort,
}
