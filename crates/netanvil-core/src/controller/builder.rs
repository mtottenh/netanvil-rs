//! Builds controllers from configuration.

use std::sync::Arc;
use std::time::{Duration, Instant};

use netanvil_types::{
    check_not_too_long, CongestionAvoidanceConfig, ConstraintClassConfig, ConstraintConfig,
    GainsConfig, IncreasePolicyConfig, InternalMetric, MetricRef, NetAnvilError, RateConfig,
    RateController, SetpointConstraintConfig, SmootherConfig, ThresholdConstraintConfig,
};

use super::arbiter::{Arbiter, ArbiterConfig};
use super::clock::Clock;
use super::constraint::{Constraint, ConstraintClass};
use super::floor::KnownGoodRate;
use super::growth::Growth;
use super::setpoint::SetpointConstraint;
use super::smoothing::Smoother;
use super::static_rate::StaticRateController;
use super::step_rate::StepRateController;
use super::threshold::ThresholdConstraint;
use super::trace::TraceRecorder;

/// The timing of the loop that a controller works in.
#[derive(Debug, Clone)]
pub struct ControlTiming {
    /// How often `update` will be called. It sets how smoothers sample and how
    /// much delay the feedback loop has.
    pub control_interval: Duration,
    /// Time from the end of a measurement window until the controller sees its
    /// metrics, and from its decision until the rate changes. Zero in a local
    /// test.
    pub metrics_delay: Duration,
    /// When a request without an answer is given up. Until the target has
    /// answered for the first time, it is given this long.
    pub request_timeout: Duration,
    /// The adaptive controller raises its ceiling over half of the test.
    pub test_duration: Duration,
}

impl ControlTiming {
    fn check(&self) -> netanvil_types::Result<()> {
        // Sums of these are added to an `Instant`.
        for (name, duration) in [
            ("control interval", self.control_interval),
            ("metrics delay", self.metrics_delay),
            ("request timeout", self.request_timeout),
        ] {
            check_not_too_long(name, duration)?;
        }
        if self.control_interval.is_zero() {
            return Err(NetAnvilError::Config(
                "control interval must be longer than zero".into(),
            ));
        }
        Ok(())
    }
}

/// Build a `Box<dyn RateController>` from a [`RateConfig`].
///
/// This is the single source of truth for `RateConfig` -> `RateController`
/// mapping, used by both the local engine and the distributed leader.
///
/// # Errors
///
/// If the configuration does not pass [`RateConfig::validate`], or if the
/// control trace file cannot be created.
pub fn build_rate_controller(
    rate: &RateConfig,
    timing: &ControlTiming,
    start_time: Instant,
    clock: Arc<dyn Clock>,
    trace_path: Option<&str>,
) -> netanvil_types::Result<Box<dyn RateController>> {
    rate.validate()?;
    timing.check()?;

    let (bounds, warmup, initial_rps, constraints, increase, cooldown, floor, rate_change_limits) =
        match rate {
            RateConfig::Static { rps } => {
                tracing::info!(rps, "rate controller: static");
                return Ok(Box::new(StaticRateController::new(*rps)));
            }
            RateConfig::Step { steps } => {
                tracing::info!(num_steps = steps.len(), "rate controller: step");
                let controller = StepRateController::new(steps.clone(), start_time, clock)?;
                return Ok(Box::new(controller));
            }
            RateConfig::Adaptive {
                bounds,
                warmup,
                initial_rps,
                constraints,
                increase,
                cooldown,
                floor,
                rate_change_limits,
            } => (
                bounds,
                warmup,
                initial_rps,
                constraints,
                increase,
                cooldown,
                floor,
                rate_change_limits,
            ),
        };

    tracing::info!(
        initial_rps = rate.initial_rps(),
        num_constraints = constraints.len(),
        min_rps = bounds.min_rps,
        max_rps = bounds.max_rps,
        has_warmup = warmup.is_some(),
        "rate controller: adaptive"
    );
    let trace = match trace_path {
        Some(path) => TraceRecorder::from_path(path).map_err(|e| {
            NetAnvilError::Config(format!("cannot create control trace file '{path}': {e}"))
        })?,
        None => TraceRecorder::Noop,
    };
    let now = clock.now();
    Ok(Box::new(Arbiter::new(ArbiterConfig {
        constraints: constraints
            .iter()
            .map(|c| build_constraint(c, rate.initial_rps(), timing.control_interval, now))
            .collect(),
        initial_rps: initial_rps.unwrap_or_else(|| rate.initial_rps()),
        bounds: bounds.clone(),
        warmup: warmup.clone(),
        growth: Growth::new(increase.clone().unwrap_or_else(default_increase)),
        cooldown: cooldown.clone().unwrap_or_default(),
        known_good: KnownGoodRate::new(floor.clone().unwrap_or_default(), now),
        limits: rate_change_limits.clone().unwrap_or_default(),
        timing: timing.clone(),
        clock,
        trace,
    })))
}

/// Without an explicit policy, growth slows down near a known failure rate.
fn default_increase() -> IncreasePolicyConfig {
    let IncreasePolicyConfig::Multiplicative { factor, .. } = IncreasePolicyConfig::default()
    else {
        unreachable!("the default increase policy is multiplicative");
    };
    IncreasePolicyConfig::Multiplicative {
        factor,
        congestion_avoidance: Some(CongestionAvoidanceConfig::default()),
    }
}

fn build_constraint(
    config: &ConstraintConfig,
    start_rate: f64,
    interval: Duration,
    now: Instant,
) -> Box<dyn Constraint> {
    match config {
        ConstraintConfig::Threshold(c) => {
            let smoother = c
                .smoother
                .clone()
                .unwrap_or_else(|| default_smoother(&c.metric));
            Box::new(ThresholdConstraint::new(
                c,
                constraint_class(c),
                Smoother::new(&smoother, interval),
                start_rate,
                interval,
                now,
            ))
        }
        ConstraintConfig::Setpoint(c) => Box::new(SetpointConstraint::new(
            c,
            Smoother::new(&setpoint_smoother(c), interval),
            interval,
            now,
        )),
    }
}

fn setpoint_smoother(c: &SetpointConstraintConfig) -> SmootherConfig {
    match (&c.smoother, &c.gains) {
        (Some(smoother), _) => smoother.clone(),
        (None, GainsConfig::Auto { smoothing, .. }) => SmootherConfig::Ema { alpha: *smoothing },
        (None, GainsConfig::Manual { .. }) => default_smoother(&c.metric),
    }
}

/// Median for latency percentiles, which have outliers; EMA for the rest.
fn default_smoother(metric: &MetricRef) -> SmootherConfig {
    use InternalMetric::{InFlightDropFraction, TimeoutFraction};
    match metric {
        MetricRef::Internal(
            InternalMetric::LatencyP50 | InternalMetric::LatencyP90 | InternalMetric::LatencyP99,
        ) => SmootherConfig::Median { size: 3 },
        // Signs of failure should be acted on quickly.
        MetricRef::Internal(TimeoutFraction | InFlightDropFraction) => {
            SmootherConfig::Ema { alpha: 0.5 }
        }
        _ => SmootherConfig::Ema { alpha: 0.3 },
    }
}

fn constraint_class(c: &ThresholdConstraintConfig) -> ConstraintClass {
    match (&c.class_override, &c.metric) {
        (Some(ConstraintClassConfig::OperatingPoint), _) => ConstraintClass::OperatingPoint,
        (Some(ConstraintClassConfig::Catastrophic), _)
        | (
            None,
            MetricRef::Internal(
                InternalMetric::TimeoutFraction | InternalMetric::InFlightDropFraction,
            ),
        ) => ConstraintClass::Catastrophic,
        (None, _) => ConstraintClass::OperatingPoint,
    }
}
