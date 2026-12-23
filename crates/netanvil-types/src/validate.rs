//! Semantic checks for rate-control configuration.

use std::collections::HashSet;
use std::time::Duration;

use crate::config::{
    ConstraintConfig, GainsConfig, IncreasePolicyConfig, InternalMetric, MetricRef, RateConfig,
    SetpointConstraintConfig, SmootherConfig, ThresholdConstraintConfig, ThresholdSource,
};
use crate::error::NetAnvilError;
use crate::POLICY_TICK;

/// Longest duration accepted anywhere in a rate configuration. Adding a few of
/// these to an `Instant` cannot overflow.
const MAX_DURATION: Duration = Duration::from_secs(365 * 24 * 3600);
/// Largest number accepted. Products of a few of these are still finite.
const MAX_NUMBER: f64 = 1e15;
/// Smallest weight of a new sample in a moving average. The average then takes
/// about an hour to follow; anything slower does not control a load test.
const MIN_WEIGHT: f64 = 0.001;
/// Largest median window, for the same reason.
const MAX_MEDIAN: usize = 1001;

type Check = std::result::Result<(), String>;

fn ensure(ok: bool, message: impl FnOnce() -> String) -> Check {
    if ok {
        Ok(())
    } else {
        Err(message())
    }
}

fn positive(name: &str, v: f64) -> Check {
    ensure(v.is_finite() && v > 0.0, || {
        format!("{name} must be a positive number, got {v}")
    })?;
    not_huge(name, v)
}

fn non_negative(name: &str, v: f64) -> Check {
    ensure(v.is_finite() && v >= 0.0, || {
        format!("{name} must be zero or a positive number, got {v}")
    })?;
    not_huge(name, v)
}

fn not_huge(name: &str, v: f64) -> Check {
    ensure(v <= MAX_NUMBER, || {
        format!("{name} must not exceed {MAX_NUMBER:e}, got {v:e}")
    })
}

fn duration(name: &str, d: Duration) -> Check {
    ensure(d <= MAX_DURATION, || {
        format!("{name} must not be longer than 365 days, got {d:?}")
    })
}

fn ticks(name: &str, n: u32) -> Check {
    ensure(POLICY_TICK.saturating_mul(n) <= MAX_DURATION, || {
        format!("{name} must not stand for more than 365 days, got {n} ticks of {POLICY_TICK:?}")
    })
}

/// Weight of a new sample in a moving average.
fn weight(name: &str, v: f64) -> Check {
    ensure((MIN_WEIGHT..=1.0).contains(&v), || {
        format!("{name} must be between {MIN_WEIGHT} and 1, got {v}")
    })
}

/// `v` in (0, 1], or in [0, 1] when `zero_ok`. Rejects NaN.
fn fraction(name: &str, v: f64, zero_ok: bool) -> Check {
    ensure(v <= 1.0 && (v > 0.0 || (zero_ok && v == 0.0)), || {
        let open = if zero_ok { "[0" } else { "(0" };
        format!("{name} must be in {open}, 1], got {v}")
    })
}

impl RateConfig {
    /// Check that a controller can be built from this configuration and will
    /// do what it says. The error names the offending field and value.
    pub fn validate(&self) -> crate::Result<()> {
        self.check()
            .map_err(|e| NetAnvilError::Config(format!("rate config: {e}")))
    }

    fn check(&self) -> Check {
        match self {
            RateConfig::Static { rps } => non_negative("rps", *rps),
            RateConfig::Step { steps } => {
                ensure(!steps.is_empty(), || "steps must not be empty".into())?;
                for (i, (offset, rps)) in steps.iter().enumerate() {
                    duration(&format!("steps[{i}] offset"), *offset)?;
                    non_negative(&format!("steps[{i}] rps"), *rps)?;
                }
                for (i, pair) in steps.windows(2).enumerate() {
                    ensure(pair[0].0 < pair[1].0, || {
                        format!(
                            "steps must be in increasing time order, but steps[{}] at {:?} \
                             does not come after steps[{i}] at {:?}",
                            i + 1,
                            pair[1].0,
                            pair[0].0
                        )
                    })?;
                }
                Ok(())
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
            } => {
                non_negative("bounds.min_rps", bounds.min_rps)?;
                positive("bounds.max_rps", bounds.max_rps)?;
                ensure(bounds.min_rps <= bounds.max_rps, || {
                    format!(
                        "bounds.min_rps ({}) must not exceed bounds.max_rps ({})",
                        bounds.min_rps, bounds.max_rps
                    )
                })?;
                let in_bounds = |name: &str, v: f64| {
                    ensure(v >= bounds.min_rps && v <= bounds.max_rps, || {
                        format!(
                            "{name} ({v}) must be within bounds ({} to {})",
                            bounds.min_rps, bounds.max_rps
                        )
                    })
                };
                if let Some(w) = warmup {
                    positive("warmup.rps", w.rps)?;
                    in_bounds("warmup.rps", w.rps)?;
                    duration("warmup.duration", w.duration)?;
                }
                if let Some(rps) = initial_rps {
                    in_bounds("initial_rps", *rps)?;
                }

                let mut ids = HashSet::new();
                for (i, c) in constraints.iter().enumerate() {
                    let (id, result) = match c {
                        ConstraintConfig::Threshold(t) => (&t.id, t.check(warmup.is_some())),
                        ConstraintConfig::Setpoint(s) => (&s.id, s.check()),
                    };
                    ensure(!id.is_empty(), || {
                        format!("constraints[{i}] has an empty id")
                    })?;
                    ensure(ids.insert(id), || {
                        format!("constraint id '{id}' is used more than once")
                    })?;
                    result.map_err(|e| format!("constraint '{id}': {e}"))?;
                }

                match increase {
                    None => {}
                    Some(IncreasePolicyConfig::Additive { increment }) => {
                        positive("increase.increment", *increment)?
                    }
                    Some(IncreasePolicyConfig::Multiplicative {
                        factor,
                        congestion_avoidance,
                    }) => {
                        ensure(factor.is_finite() && *factor > 1.0, || {
                            format!("increase.factor must be greater than 1, got {factor}")
                        })?;
                        not_huge("increase.factor", *factor)?;
                        if let Some(ca) = congestion_avoidance {
                            let name = "increase.congestion_avoidance";
                            fraction(
                                &format!("{name}.trigger_threshold"),
                                ca.trigger_threshold,
                                false,
                            )?;
                            positive(&format!("{name}.additive_fraction"), ca.additive_fraction)?;
                            weight(&format!("{name}.failure_rate_alpha"), ca.failure_rate_alpha)?;
                        }
                    }
                }
                if let Some(c) = cooldown {
                    ticks("cooldown.min_ticks", c.min_ticks)?;
                    non_negative("cooldown.recovery_multiplier", c.recovery_multiplier)?;
                    if let Some(delay) = c.feedback_delay {
                        duration("cooldown.feedback_delay", delay)?;
                    }
                }
                if let Some(f) = floor {
                    fraction("floor.fraction", f.fraction, true)?;
                    ensure(!f.window.is_zero(), || {
                        "floor.window must be longer than zero".into()
                    })?;
                    duration("floor.window", f.window)?;
                }
                if let Some(l) = rate_change_limits {
                    positive("rate_change_limits.max_increase_pct", l.max_increase_pct)?;
                    fraction(
                        "rate_change_limits.max_decrease_pct",
                        l.max_decrease_pct,
                        false,
                    )?;
                }
                Ok(())
            }
        }
    }
}

impl ConstraintConfig {
    /// The constraint's identifier, unique within a [`RateConfig`].
    pub fn id(&self) -> &str {
        match self {
            ConstraintConfig::Threshold(t) => &t.id,
            ConstraintConfig::Setpoint(s) => &s.id,
        }
    }
}

impl MetricRef {
    fn check(&self) -> Check {
        match self {
            MetricRef::Internal(_) => Ok(()),
            MetricRef::External(ext) => ticks("metric.stale_after_ticks", ext.stale_after_ticks),
        }
    }
}

impl ThresholdConstraintConfig {
    fn check(&self, has_warmup: bool) -> Check {
        use InternalMetric::*;
        if let MetricRef::Internal(m @ (ThroughputSend | ThroughputRecv)) = &self.metric {
            return Err(format!(
                "a Threshold on {m:?} is not supported, because it only falls when load is \
                 reduced; use a Setpoint constraint"
            ));
        }
        match &self.threshold_source {
            ThresholdSource::Absolute { threshold } => positive("threshold", *threshold)?,
            ThresholdSource::FromBaseline {
                threshold_from_baseline: b,
            } => {
                ensure(
                    matches!(
                        self.metric,
                        MetricRef::Internal(LatencyP50 | LatencyP90 | LatencyP99)
                    ),
                    || {
                        format!(
                            "threshold_from_baseline needs a latency metric, not {:?}; \
                             use an absolute threshold",
                            self.metric
                        )
                    },
                )?;
                ensure(has_warmup, || {
                    "threshold_from_baseline needs a warmup to measure the baseline in; \
                     add a warmup block or use an absolute threshold"
                        .into()
                })?;
                positive("threshold_from_baseline.multiplier", b.multiplier)?;
                ensure(b.multiplier > 1.0, || {
                    format!(
                        "threshold_from_baseline.multiplier must be greater than 1, got {}",
                        b.multiplier
                    )
                })?;
                non_negative(
                    "threshold_from_baseline.baseline_floor_ms",
                    b.baseline_floor_ms,
                )?;
            }
        }
        self.metric.check()?;
        check_smoother(self.smoother.as_ref())?;
        ensure(self.persistence >= 1, || {
            "persistence must be at least 1".into()
        })?;
        ticks("persistence", self.persistence)?;
        if let Some(cap) = self.self_caused_cap {
            positive("self_caused_cap", cap)?;
        }
        if let Some(b) = &self.backoff {
            for (name, v) in [
                ("backoff.gentle", b.gentle),
                ("backoff.moderate", b.moderate),
                ("backoff.hard", b.hard),
            ] {
                ensure(v > 0.0 && v < 1.0, || {
                    format!("{name} must be between 0 and 1 (exclusive), got {v}")
                })?;
            }
            ensure(b.gentle >= b.moderate && b.moderate >= b.hard, || {
                format!(
                    "backoff factors must not increase with severity, got gentle {}, \
                     moderate {}, hard {}",
                    b.gentle, b.moderate, b.hard
                )
            })?;
        }
        Ok(())
    }
}

impl SetpointConstraintConfig {
    fn check(&self) -> Check {
        use InternalMetric::*;
        if let MetricRef::Internal(m @ (TimeoutFraction | InFlightDropFraction)) = &self.metric {
            return Err(format!(
                "a Setpoint on {m:?} is not supported; use a Threshold constraint"
            ));
        }
        self.metric.check()?;
        positive("target", self.target)?;
        check_smoother(self.smoother.as_ref())?;
        match self.gains {
            GainsConfig::Auto {
                autotune_duration,
                smoothing,
            } => {
                duration("gains.autotune_duration", autotune_duration)?;
                weight("gains.smoothing", smoothing)
            }
            GainsConfig::Manual { kp, ki, kd } => {
                non_negative("gains.kp", kp)?;
                positive("gains.ki", ki).map_err(|e| {
                    format!("{e} (without integral action the target is not reached)")
                })?;
                non_negative("gains.kd", kd)
            }
        }
    }
}

fn check_smoother(smoother: Option<&SmootherConfig>) -> Check {
    match smoother {
        None | Some(SmootherConfig::None) => Ok(()),
        Some(SmootherConfig::Ema { alpha }) => weight("smoother.alpha", *alpha),
        Some(SmootherConfig::Median { size }) => ensure((1..=MAX_MEDIAN).contains(size), || {
            format!("smoother.size must be between 1 and {MAX_MEDIAN}, got {size}")
        }),
    }
}
