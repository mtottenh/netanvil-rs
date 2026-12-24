//! The interface between the arbiter and its constraints.

use std::time::{Duration, Instant};

use netanvil_types::MetricsSummary;
use serde::{Deserialize, Serialize};

use super::history::RateHistory;
use super::wrong_way::Bound;

/// What a constraint sees when it is evaluated.
pub struct EvalContext<'a> {
    pub summary: &'a MetricsSummary,
    pub now: Instant,
    /// Seconds since the previous evaluation.
    pub dt: f64,
    /// The rate that was applied while `summary` was measured.
    pub rate: f64,
    /// Rates of earlier windows, up to and including this one.
    pub history: &'a RateHistory,
    /// Time from a rate change until unsmoothed metrics show its effect.
    pub delay: Duration,
    /// When the rate last went up.
    pub last_increase: Option<Instant>,
}

/// How serious a violation of the constraint is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConstraintClass {
    /// The target is outside its operating point but still works. Backoff is
    /// limited by the known-good floor.
    OperatingPoint,
    /// The target or client is failing (timeouts, dropped requests). Backoff
    /// ignores the floor, and the constraint is active during warmup.
    Catastrophic,
}

/// What a constraint wants to happen to the rate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RateRequest {
    /// It has no data and is configured to stay out of the decision.
    Absent,
    /// The rate may grow as fast as the increase policy says.
    Allow,
    /// The rate may grow at this fraction (0-1) of the normal speed.
    Slow(f64),
    /// The rate must not grow.
    Hold,
    /// The rate should be multiplied by this factor (0-1), once.
    Cut(f64),
    /// The rate should be this value.
    Track(f64),
}

#[derive(Debug, Clone, Copy)]
pub struct Evaluation {
    pub request: RateRequest,
    /// Metric relative to its limit or target: 1.0 is at the limit, above is
    /// worse.
    pub severity: f64,
    /// Same for this window alone, without smoothing and upper bound. Shows
    /// whether a violation that is off the scale shrinks.
    pub momentary: f64,
    /// The limit is exceeded. Not set by a setpoint that tracks its target,
    /// because it is expected to move around it.
    pub violated: bool,
    /// Measured, and good enough to call the current rate healthy.
    pub healthy: bool,
}

impl Evaluation {
    /// The metric was not measured in this window: do not change anything.
    pub fn hold_without_data(last_severity: f64) -> Self {
        Self {
            request: RateRequest::Hold,
            severity: last_severity,
            momentary: last_severity,
            violated: false,
            healthy: false,
        }
    }
}

/// One input to the arbiter's decision.
///
/// `evaluate` is called once per control interval, followed by `settle` with
/// the rate that was actually chosen.
pub trait Constraint {
    fn id(&self) -> &str;

    fn class(&self) -> ConstraintClass;

    /// Delay that the constraint's own smoothing adds to its metric.
    fn signal_lag(&self) -> Duration;

    fn evaluate(&mut self, ctx: &EvalContext) -> Evaluation;

    /// What `evaluate` has just read may still describe a higher rate that
    /// somebody has replaced: do not let it influence later evaluations.
    fn disregard(&mut self) {}

    /// Learn what rate will be applied next, whoever decided it, and which one
    /// it replaces.
    fn settle(&mut self, before: f64, applied: f64);

    /// After `settle`, except during warmup: `rate` applies for another `dt`. That
    /// was decided by the constraint `by`, or by none, and may be a bound.
    fn decided(&mut self, rate: f64, by: Option<&str>, bound: Option<Bound>, dt: Duration);

    /// Somebody else decides on the rate from now on, until `on_resume`.
    fn on_pause(&mut self);

    /// Called instead of `evaluate` during warmup, unless the constraint is
    /// catastrophic.
    fn observe_warmup(&mut self, _ctx: &EvalContext) {}

    /// Control was handed back after a time in which the constraint was not
    /// evaluated: forget what no longer describes the present.
    fn on_resume(&mut self, now: Instant);

    /// What the user has to know about the control so far, in full sentences
    /// without a period.
    fn warnings(&self) -> Vec<String>;

    /// Internal values for the control trace.
    fn state(&self) -> Vec<(String, f64)>;

    /// Actions that `apply_update` accepts.
    fn actions(&self) -> &'static [&'static str];

    /// Change a parameter at runtime.
    fn apply_update(
        &mut self,
        action: &str,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value, String>;
}
