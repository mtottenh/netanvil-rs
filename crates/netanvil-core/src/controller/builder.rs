//! Builds controllers from configuration.

use std::sync::Arc;
use std::time::{Duration, Instant};

use netanvil_types::{
    CongestionAvoidanceConfig, ConstraintClassConfig, ConstraintConfig, GainsConfig,
    IncreasePolicyConfig, InternalMetric, MetricRef, NetAnvilError, RateConfig, RateController,
    SetpointConstraintConfig, SmootherConfig, ThresholdConstraintConfig,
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

/// Build a `Box<dyn RateController>` from a [`RateConfig`].
///
/// This is the single source of truth for `RateConfig` -> `RateController`
/// mapping, used by both the local engine and the distributed leader.
///
/// `control_interval` is how often `update` will be called. It sets how
/// smoothers sample and how much delay the feedback loop has.
///
/// # Errors
///
/// If the configuration does not pass [`RateConfig::validate`], or if the
/// control trace file cannot be created.
pub fn build_rate_controller(
    rate: &RateConfig,
    control_interval: Duration,
    start_time: Instant,
    test_duration: Duration,
    clock: Arc<dyn Clock>,
    trace_path: Option<&str>,
) -> netanvil_types::Result<Box<dyn RateController>> {
    rate.validate()?;
    if control_interval.is_zero() {
        return Err(NetAnvilError::Config(
            "control interval must be longer than zero".into(),
        ));
    }

    let RateConfig::Adaptive {
        bounds,
        warmup,
        initial_rps,
        constraints,
        increase,
        cooldown,
        floor,
        rate_change_limits,
    } = rate
    else {
        return Ok(match rate {
            RateConfig::Step { steps } => {
                tracing::info!(num_steps = steps.len(), "rate controller: step");
                Box::new(StepRateController::new(steps.clone(), start_time, clock)?)
            }
            _ => {
                tracing::info!(rps = rate.initial_rps(), "rate controller: static");
                Box::new(StaticRateController::new(rate.initial_rps()))
            }
        });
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
            .map(|c| build_constraint(c, control_interval, now))
            .collect(),
        initial_rps: initial_rps.unwrap_or_else(|| rate.initial_rps()),
        bounds: bounds.clone(),
        warmup: warmup.clone(),
        growth: Growth::new(increase.clone().unwrap_or_else(default_increase)),
        cooldown: cooldown.clone().unwrap_or_default(),
        known_good: KnownGoodRate::new(floor.clone().unwrap_or_default(), now),
        limits: rate_change_limits.clone().unwrap_or_default(),
        control_interval,
        test_duration,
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
