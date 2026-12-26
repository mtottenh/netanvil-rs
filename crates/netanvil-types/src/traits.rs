use std::future::Future;
use std::time::{Duration, Instant};

use crate::controller::{ControllerInfo, ControllerType};
use crate::counts::Counts;
use crate::metrics::{
    ConnectionUse, MetricsSnapshot, MetricsSummary, PacketCounterDeltas, RateDecision,
};
use crate::request::{ExecutionResult, HttpRequestSpec, ProtocolSpec, RequestContext};
use crate::target::{TargetChanges, Targets};

// ---------------------------------------------------------------------------
// Hot-path traits: per-core, !Send, called at high frequency.
// No Send/Sync bounds. No supertrait requirements.
//
// Generator, Transformer, and Executor are generic over a protocol-specific
// Spec type via an associated type. For HTTP, Spec = HttpRequestSpec.
// Future protocols (TCP, UDP, gRPC) define their own spec types.
// ---------------------------------------------------------------------------

/// Computes when to fire the next request.
///
/// Implementations: ConstantRateScheduler, PoissonScheduler
pub trait RequestScheduler: Send {
    /// When the next request is due, without consuming it.
    fn peek(&self) -> NextRequest;

    /// Consume the next request and return its intended send time.
    /// Returns `None` whenever [`peek`](Self::peek) reports `IdleUntil`.
    fn next_request_time(&mut self) -> Option<Instant>;

    /// Change this core's target request rate as of `now`.
    ///
    /// The pending request moves accordingly, so callers must `peek` again.
    /// A rate of 0 pauses the schedule. NaN, infinite and negative rates are
    /// ignored; implementations must not panic on them.
    fn update_rate(&mut self, rps: f64, now: Instant);

    /// Give up on all requests due before `now`. Returns how many there were.
    /// Implementations should not take time proportional to that number.
    fn skip_overdue(&mut self, now: Instant) -> u64 {
        let mut skipped = 0;
        while matches!(self.peek(), NextRequest::At(t) if t < now) {
            self.next_request_time();
            skipped += 1;
        }
        skipped
    }
}

/// Answer of [`RequestScheduler::peek`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NextRequest {
    /// The next request is due at this time.
    At(Instant),
    /// Nothing is due at the current rate: the schedule is paused, or the next
    /// request would fall after its end. A rate change can still produce
    /// requests until the given time (`None`: indefinitely).
    IdleUntil(Option<Instant>),
}

/// Why a [`RequestGenerator`] produced no request.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct GenerateError(pub String);

/// Creates protocol-specific request specifications from context.
///
/// Implementations: SimpleGenerator, HybridGenerator, WasmGenerator, LuaJitGenerator
pub trait RequestGenerator {
    type Spec: ProtocolSpec;

    /// Create the next request.
    ///
    /// On an error nothing is sent for this slot of the schedule. It is
    /// counted as a generator error, apart from the errors of the target.
    fn generate(&mut self, context: &RequestContext) -> Result<Self::Spec, GenerateError>;

    /// Called with the result of a completed request.
    ///
    /// Invoked on the I/O worker main loop BEFORE the next `generate()` call,
    /// so `&mut self` is safe. Only called when `wants_responses()` returns true.
    /// Enables stateful session simulation, custom assertions, and adaptive payloads.
    fn on_response(&mut self, _result: &ExecutionResult) {}

    /// Whether this generator wants response callbacks via `on_response`.
    ///
    /// When false (default), zero overhead — no queue created, no results cloned.
    /// When true, the I/O worker queues completed `ExecutionResult`s and delivers
    /// them before each `generate()` call. The queue is limited in number and in
    /// bytes; what does not fit is dropped.
    fn wants_responses(&self) -> bool {
        false
    }

    /// Whether `on_response` looks at the `response_body` of the results.
    ///
    /// When false (default), executors need not keep the bodies.
    fn wants_response_bodies(&self) -> bool {
        false
    }

    /// Replace the targets mid-test. Default: no-op.
    ///
    /// A generator that implements this has to say so in
    /// [`target_changes`](Self::target_changes), or it is never called.
    fn update_targets(&mut self, _targets: Targets) {}

    /// Whether [`update_targets`](Self::update_targets) has an effect. One
    /// generator is asked before the test starts, for all of them.
    fn target_changes(&self) -> TargetChanges {
        TargetChanges::Refused("the generator of this test does not take new targets")
    }
}

/// Modifies requests before execution.
///
/// Uses `&self` for `transform` (called from Rc-shared context).
/// Uses `&self` for `update_metadata` (interior mutability via RefCell).
///
/// Implementations: NoopTransformer, HeaderTransformer
pub trait RequestTransformer {
    type Spec: ProtocolSpec;

    fn transform(&self, spec: Self::Spec, context: &RequestContext) -> Self::Spec;

    /// Replace protocol-specific metadata mid-test.
    /// For HTTP: headers as key-value pairs. Default: no-op.
    fn update_metadata(&self, _metadata: Vec<(String, String)>) {}
}

/// Source of protocol-level packet counters (UDP loss bitmap, TCP_INFO, etc.).
///
/// Shared between the executor (which populates it) and the metrics collector
/// (which reads it during `snapshot()`).  Implementations use interior
/// mutability and return deltas since the last call.
pub trait PacketCounterSource: Default {
    fn take_packet_deltas(&self) -> PacketCounterDeltas;

    /// Declare every message still waiting for a reply lost.
    ///
    /// Called before the last `take_packet_deltas` of a test: no reply that
    /// arrives later can be observed, so leaving those messages unaccounted
    /// would hide a target that stopped answering. Must not count a message
    /// again when its request ends afterwards.
    fn flush_outstanding(&self) {}

    /// Stop tracking the messages sent so far, so that what becomes of them is
    /// not counted. Called when the warmup ends.
    fn forget_outstanding(&self) {}
}

/// No-op packet counter source for protocols that don't track packet loss.
#[derive(Debug, Default)]
pub struct NoopPacketSource;

impl PacketCounterSource for NoopPacketSource {
    #[inline]
    fn take_packet_deltas(&self) -> PacketCounterDeltas {
        PacketCounterDeltas::default()
    }
}

/// Executes requests against the target system.
///
/// Takes `&self` because it is `Rc`-shared across concurrent spawned tasks
/// on a single core. Uses interior mutability for connection pool state.
///
/// Implementations report the time from the start of `execute` to completion
/// as `TimingBreakdown::total`. Time spent waiting before `execute` runs is
/// measured by the worker and must not be included.
///
/// Implementations: HttpExecutor (netanvil-http)
pub trait RequestExecutor {
    type Spec: ProtocolSpec;
    type PacketSource: PacketCounterSource;

    fn execute(
        &self,
        spec: &Self::Spec,
        context: &RequestContext,
    ) -> impl Future<Output = ExecutionResult>;

    /// The targets of the test changed. Requests to other targets may still be
    /// running; what the executor keeps open for later ones can be closed.
    /// Every `execute` for a request made before the change has been polled at
    /// least once by then.
    fn update_targets(&self, _targets: &Targets) {}

    /// At most `limit` calls of `execute` will run at once; `None` = unlimited.
    /// Called before the first of them. Further requests are dropped, so an
    /// executor that lets requests wait for something unlikely should stop that
    /// before the limit is reached.
    fn set_in_flight_limit(&self, _limit: Option<usize>) {}

    /// A request was dropped because of that limit. As long as none of the
    /// running ones completes, this is all the executor hears, so one that can
    /// end requests early to make room should do so now. Called for every
    /// dropped request.
    fn in_flight_limit_reached(&self) {}

    /// How the connections are used right now. `None` if that is not known, such
    /// as when a library lets requests wait and does not say so. Called for each
    /// report of the worker, not for each request.
    fn connection_use(&self) -> Option<ConnectionUse> {
        None
    }

    /// Return the packet counter source shared with this executor.
    /// Called once per I/O worker at setup time, not on the hot path.
    fn packet_counter_source(&self) -> Option<Self::PacketSource> {
        None
    }
}

/// Records per-request metrics. `Rc`-shared across spawned tasks.
/// Uses interior mutability (`RefCell<Histogram>`, `Cell<u64>` counters).
///
/// Implementations: HdrMetricsCollector (netanvil-metrics)
pub trait MetricsCollector {
    fn record(&self, result: &ExecutionResult);
    /// Count a request that was never sent because `generate()` failed. It is
    /// not a completed request: it must not affect request counts, error
    /// counts or latencies.
    fn record_generator_error(&self, error: &GenerateError);
    /// What has been counted since the previous snapshot. The window goes on.
    fn counts(&self) -> Counts;
    /// Return everything recorded since the previous snapshot and start a new
    /// window.
    fn snapshot(&self) -> MetricsSnapshot;
    /// Count messages still waiting for a reply as lost, see
    /// [`PacketCounterSource::flush_outstanding`]. Default: there are none.
    fn flush_outstanding(&self) {}
    /// Do not count what becomes of the messages sent so far, see
    /// [`PacketCounterSource::forget_outstanding`]. Default: there are none.
    fn forget_outstanding(&self) {}
    /// Take back a snapshot whose contents have been consumed, so that its
    /// buffers can be reused. Its histograms must already be empty, see
    /// [`MetricsSnapshot::clear_histograms`]. Default: drop it.
    fn recycle(&self, _spent: MetricsSnapshot) {}
}

// ---------------------------------------------------------------------------
// Blanket impls for boxed traits.
// These allow the engine to construct components from config at runtime
// while the Worker remains generic (monomorphized over Box<dyn Trait>).
// The vtable dispatch cost (~1ns) is negligible at per-request frequency.
// ---------------------------------------------------------------------------

impl RequestScheduler for Box<dyn RequestScheduler> {
    fn peek(&self) -> NextRequest {
        (**self).peek()
    }
    fn next_request_time(&mut self) -> Option<Instant> {
        (**self).next_request_time()
    }
    fn skip_overdue(&mut self, now: Instant) -> u64 {
        (**self).skip_overdue(now)
    }
    fn update_rate(&mut self, rps: f64, now: Instant) {
        (**self).update_rate(rps, now)
    }
}

impl<G: RequestGenerator + ?Sized> RequestGenerator for Box<G> {
    type Spec = G::Spec;
    fn generate(&mut self, context: &RequestContext) -> Result<Self::Spec, GenerateError> {
        (**self).generate(context)
    }
    fn on_response(&mut self, result: &ExecutionResult) {
        (**self).on_response(result)
    }
    fn wants_responses(&self) -> bool {
        (**self).wants_responses()
    }
    fn wants_response_bodies(&self) -> bool {
        (**self).wants_response_bodies()
    }
    fn update_targets(&mut self, targets: Targets) {
        (**self).update_targets(targets)
    }
    fn target_changes(&self) -> TargetChanges {
        (**self).target_changes()
    }
}

impl EventRecorder for Box<dyn EventRecorder> {
    fn record(&self, result: &ExecutionResult, warmup: bool) {
        (**self).record(result, warmup)
    }
    fn flush(&self) {
        (**self).flush()
    }
    fn finish(&self) {
        (**self).finish()
    }
    fn take_lost(&self) -> u64 {
        (**self).take_lost()
    }
}

impl<T: RequestTransformer + ?Sized> RequestTransformer for Box<T> {
    type Spec = T::Spec;
    fn transform(&self, spec: Self::Spec, context: &RequestContext) -> Self::Spec {
        (**self).transform(spec, context)
    }
    fn update_metadata(&self, metadata: Vec<(String, String)>) {
        (**self).update_metadata(metadata)
    }
}

// ---------------------------------------------------------------------------
// Per-request event recording trait: streams individual request records.
// Separate from MetricsCollector (which produces aggregates).
// ---------------------------------------------------------------------------

/// Records per-request events to a streaming sink (Arrow IPC file, etc.).
///
/// One instance per I/O worker core. Uses `&self` with interior mutability
/// (same contract as `MetricsCollector`). Called on the hot path — keep fast.
///
/// Implementations: `NoopEventRecorder` (netanvil-types), `ArrowEventRecorder` (netanvil-events)
pub trait EventRecorder {
    /// Record a completed request event. `warmup`: the request belongs to the
    /// warmup, which the results leave out.
    fn record(&self, result: &ExecutionResult, warmup: bool);
    /// Pass buffered records on to the underlying sink. Must not block.
    fn flush(&self);
    /// Called once, after the last record. Returns when the output is complete.
    fn finish(&self) {
        self.flush();
    }
    /// How many more records are missing in the output since the last call.
    fn take_lost(&self) -> u64 {
        0
    }
}

/// No-op event recorder. Zero overhead when event logging is disabled.
pub struct NoopEventRecorder;

impl EventRecorder for NoopEventRecorder {
    #[inline(always)]
    fn record(&self, _result: &ExecutionResult, _warmup: bool) {}
    #[inline(always)]
    fn flush(&self) {}
}

// ---------------------------------------------------------------------------
// Convenience type aliases for HTTP-specific trait objects.
// ---------------------------------------------------------------------------

/// HTTP request generator (trait object).
pub type HttpGenerator = dyn RequestGenerator<Spec = HttpRequestSpec>;

/// HTTP request transformer (trait object).
pub type HttpTransformer = dyn RequestTransformer<Spec = HttpRequestSpec>;

// ---------------------------------------------------------------------------
// Control-plane trait: runs in coordinator, called once per control interval.
// ---------------------------------------------------------------------------

/// Pure computation: metrics summary in, rate decision out.
///
/// The coordinator owns the controller exclusively — no sharing, no Send needed.
///
/// Implementations: StaticRateController, StepRateController, Arbiter
pub trait RateController {
    fn update(&mut self, summary: &MetricsSummary) -> RateDecision;
    fn current_rate(&self) -> f64;

    /// In how much time the rate changes next even if nothing is measured, as in
    /// a schedule. The coordinator does not wait for the end of a window then,
    /// but calls [`take_change`](Self::take_change) after that time. Default:
    /// never.
    ///
    /// This is not a point in time because the controller's clock need not be
    /// that of the coordinator.
    fn until_next_change(&self) -> Option<Duration> {
        None
    }

    /// The new rate, if [`until_next_change`](Self::until_next_change) is over.
    /// After that, `until_next_change` is about the one after it.
    fn take_change(&mut self) -> Option<f64> {
        None
    }

    /// The coordinator holds the rate at `rps` from now on. There are no updates
    /// until it calls `resume_from`. Called again if the held rate changes.
    fn pause(&mut self, _rps: f64) {}

    /// Called when the coordinator stops holding the rate and hands control
    /// back. `rps` is the rate the workers were actually running at.
    /// Feedback controllers must continue from it instead of from the rate they
    /// last chose. Default: no-op, for controllers whose schedule or fixed rate
    /// stays authoritative.
    fn resume_from(&mut self, _rps: f64) {}

    /// Return controller-specific state as key-value pairs for Prometheus.
    /// The distributed coordinator includes these in progress updates so
    /// they can be rendered as gauges (e.g., ramp ceiling, effective ceiling).
    /// Default: empty (no custom state to export).
    fn controller_state(&self) -> Vec<(&'static str, f64)> {
        Vec::new()
    }

    /// Return structured information about the controller for introspection.
    /// Default: returns a minimal description with no editable actions.
    fn controller_info(&self) -> ControllerInfo {
        ControllerInfo {
            controller_type: ControllerType::Static,
            current_rps: self.current_rate(),
            editable_actions: vec![],
            params: serde_json::Value::Null,
        }
    }

    /// The same for somebody who asks again and again. A schedule can have many
    /// thousands of steps, so this only has those near the current one. Default:
    /// everything, for controllers that have little to say.
    fn controller_info_in_brief(&self) -> ControllerInfo {
        self.controller_info()
    }

    /// Called when the test ends. A controller that records its decisions has to
    /// complete that record, and to say if some of it is lost.
    fn finish(&mut self) -> Result<(), String> {
        Ok(())
    }

    /// What the user has to know to make sense of the rates of this test, for
    /// example that a signal was missing. Default: nothing.
    fn warnings(&self) -> Vec<String> {
        Vec::new()
    }

    /// Return the name of the binding constraint from the last tick.
    /// Default: None (controller doesn't track binding constraints).
    fn last_binding(&self) -> Option<&str> {
        None
    }

    /// Apply a typed parameter update. Returns a JSON response body on
    /// success, or an error message on failure.
    ///
    /// The `action` string and `params` JSON are parsed from the PUT body.
    /// Each controller type handles its own action set; unrecognized actions
    /// return Err.
    ///
    /// Default: rejects all actions.
    fn apply_update(
        &mut self,
        action: &str,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let _ = params;
        Err(format!(
            "action '{}' is not valid for controller type '{:?}'",
            action,
            self.controller_info().controller_type
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HttpRequestSpec;

    struct Asks(bool);

    impl RequestGenerator for Asks {
        type Spec = HttpRequestSpec;
        fn generate(&mut self, _context: &RequestContext) -> Result<Self::Spec, GenerateError> {
            unreachable!()
        }
        fn wants_responses(&self) -> bool {
            true
        }
        fn wants_response_bodies(&self) -> bool {
            self.0
        }
    }

    #[test]
    fn a_boxed_generator_asks_for_the_same() {
        fn asks(generator: impl RequestGenerator) -> [bool; 2] {
            let bodies = generator.wants_response_bodies();
            [generator.wants_responses(), bodies]
        }
        for bodies in [false, true] {
            let boxed: Box<dyn RequestGenerator<Spec = HttpRequestSpec>> = Box::new(Asks(bodies));
            assert_eq!(asks(boxed), [true, bodies]);
        }
    }
}
