//! Threshold constraint: enforce a limit on a metric.

use std::time::{Duration, Instant};

use netanvil_types::{
    BackoffConfig, BaselineMultiplier, SignalDirection, ThresholdConstraintConfig, ThresholdSource,
    POLICY_TICK,
};
use serde_json::json;

use super::constraint::{Constraint, ConstraintClass, EvalContext, Evaluation, RateRequest};
use super::metric::{MetricSource, Reading};
use super::smoothing::{median, Smoother};
use super::wrong_way::Bound;

/// Severity from which growth slows down.
const SLOW_FROM: f64 = 0.70;
/// Severity from which the rate no longer grows. Close to 1 so that the limit
/// is actually approached.
const HOLD_FROM: f64 = 0.95;
/// Severity that is acted on without waiting for persistence.
pub const EXTREME_SEVERITY: f64 = 3.0;
/// Severities are capped here so that one absurd sample cannot occupy a
/// smoother for minutes.
const MAX_SEVERITY: f64 = 10.0;
/// Where a signal that should be high is capped, relative to its limit, for the
/// same reason. Anything above `1 / SLOW_FROM` is equally fine.
const PLENTY: f64 = 2.0;
/// Extra time a mild violation must last if we did not cause it.
const FOREIGN_PATIENCE: Duration = POLICY_TICK.saturating_mul(3);
/// Warmup windows needed to derive a limit from the baseline.
const BASELINE_SAMPLES: usize = 3;

enum Limit {
    Known(f64),
    /// To be derived from latencies seen at the warmup rate.
    Pending {
        rule: BaselineMultiplier,
        /// The warmup rate. Latency at a higher rate is not a baseline.
        rate: f64,
        /// Windows ending before this may show an earlier, higher rate.
        valid_from: Option<Instant>,
        samples: Vec<f64>,
    },
}

pub struct ThresholdConstraint {
    id: String,
    class: ConstraintClass,
    source: MetricSource,
    smoother: Smoother,
    interval: Duration,
    limit: Limit,
    persistence: Duration,
    self_caused_cap: Option<f64>,
    backoff: BackoffConfig,
    /// When the current violation was first seen.
    violated_since: Option<Instant>,
    last_severity: f64,
    /// Severity of the last window alone.
    last_momentary: f64,
}

impl ThresholdConstraint {
    /// `config` must have passed `RateConfig::validate`. `warmup_rate` is where
    /// a limit relative to the baseline is learned.
    pub fn new(
        config: &ThresholdConstraintConfig,
        class: ConstraintClass,
        smoother: Smoother,
        warmup_rate: f64,
        interval: Duration,
        now: Instant,
    ) -> Self {
        Self {
            id: config.id.clone(),
            class,
            source: MetricSource::new(config.metric.clone(), now),
            smoother,
            interval,
            limit: match &config.threshold_source {
                ThresholdSource::Absolute { threshold } => Limit::Known(*threshold),
                ThresholdSource::FromBaseline {
                    threshold_from_baseline,
                } => Limit::Pending {
                    rule: threshold_from_baseline.clone(),
                    rate: warmup_rate,
                    valid_from: None,
                    samples: Vec::new(),
                },
            },
            persistence: POLICY_TICK * config.persistence.saturating_sub(1),
            self_caused_cap: config.self_caused_cap,
            backoff: config.backoff.clone().unwrap_or_default(),
            violated_since: None,
            last_severity: 0.0,
            last_momentary: 0.0,
        }
    }

    fn severity(&self, value: f64, limit: f64) -> f64 {
        match self.source.direction() {
            SignalDirection::HigherIsWorse => value.max(0.0) / limit,
            SignalDirection::LowerIsWorse if value > 0.0 => limit / value,
            SignalDirection::LowerIsWorse => f64::INFINITY,
        }
    }

    /// Bound a value to the range in which severities differ, so that a single
    /// bad sample is forgotten after a few good ones, whichever way it is off.
    fn plausible(&self, value: f64, limit: f64) -> f64 {
        match self.source.direction() {
            SignalDirection::HigherIsWorse => value.clamp(0.0, limit * MAX_SEVERITY),
            SignalDirection::LowerIsWorse => value.clamp(limit / MAX_SEVERITY, limit * PLENTY),
        }
    }

    /// Collect a baseline sample.
    fn learn_limit(&mut self, ctx: &EvalContext) {
        let Limit::Pending {
            rate,
            valid_from,
            samples,
            ..
        } = &mut self.limit
        else {
            return;
        };
        if ctx.rate > *rate * 1.01 {
            *valid_from = Some(ctx.now + ctx.delay);
            return;
        }
        if valid_from.is_some_and(|t| ctx.now < t) {
            return;
        }
        if let Reading::Value(ms) = self.source.read(ctx, None) {
            if ms.is_finite() {
                samples.push(ms);
            }
        }
    }

    /// Set the limit once there are enough baseline samples.
    fn finish_baseline(&mut self) {
        let Limit::Pending { rule, samples, .. } = &self.limit else {
            return;
        };
        if samples.len() < BASELINE_SAMPLES {
            return;
        }
        let observed_ms = median(samples.iter().copied());
        let limit = observed_ms.max(rule.baseline_floor_ms) * rule.multiplier;
        tracing::info!(
            constraint = %self.id,
            observed_ms,
            floor_ms = rule.baseline_floor_ms,
            multiplier = rule.multiplier,
            limit_ms = limit,
            "limit derived from warmup baseline"
        );
        self.limit = Limit::Known(limit);
    }

    /// Time the violation must have lasted before the rate is cut.
    fn patience(&self, severity: f64, ctx: &EvalContext) -> Duration {
        if severity >= EXTREME_SEVERITY {
            return Duration::ZERO;
        }
        let recent = (POLICY_TICK * 2).max(ctx.delay + self.signal_lag());
        let self_caused = ctx
            .last_increase
            .is_some_and(|t| ctx.now.duration_since(t) <= recent);
        match self.self_caused_cap {
            Some(cap) if severity < cap && !self_caused => self.persistence + FOREIGN_PATIENCE,
            _ => self.persistence,
        }
    }

    fn cut_factor(&self, severity: f64) -> f64 {
        if severity >= 2.0 {
            self.backoff.hard
        } else if severity >= 1.5 {
            self.backoff.moderate
        } else {
            self.backoff.gentle
        }
    }
}

impl Constraint for ThresholdConstraint {
    fn id(&self) -> &str {
        &self.id
    }

    fn class(&self) -> ConstraintClass {
        self.class
    }

    fn signal_lag(&self) -> Duration {
        self.source.lag(&self.smoother, self.interval)
    }

    fn evaluate(&mut self, ctx: &EvalContext) -> Evaluation {
        self.finish_baseline();
        let limit = match self.limit {
            Limit::Known(limit) => limit,
            Limit::Pending { rate, .. } => {
                // Growing without knowing the limit would be a guess, so stay
                // at the warmup rate until the baseline is known, or go back to
                // it if control was handed over at a higher one.
                self.learn_limit(ctx);
                return Evaluation {
                    request: RateRequest::Track(rate.min(ctx.rate)),
                    ..Evaluation::hold_without_data(0.0)
                };
            }
        };

        let (severity, momentary) = match self.source.read(ctx, Some(limit)) {
            Reading::Value(value) => {
                self.smoother
                    .set_interval(self.source.spacing(self.interval));
                let smoothed = self.smoother.smooth(self.plausible(value, limit));
                (self.severity(smoothed, limit), self.severity(value, limit))
            }
            Reading::Gap => return Evaluation::hold_without_data(self.last_severity),
            Reading::Lost(behavior) => {
                self.smoother.reset();
                self.violated_since = None;
                return super::lost_signal(
                    behavior,
                    ctx.rate,
                    self.source.retreat(limit),
                    self.backoff.hard,
                );
            }
        };
        // Two bad windows in a row, the second of them very bad, are not noise.
        let sudden = momentary >= EXTREME_SEVERITY && self.last_momentary >= 1.0;
        let severity = match sudden {
            true => severity.max(self.last_momentary.min(MAX_SEVERITY)),
            false => severity,
        };
        self.last_severity = severity;
        self.last_momentary = momentary;

        let request = if severity >= 1.0 {
            let since = *self.violated_since.get_or_insert(ctx.now);
            if sudden || ctx.now.duration_since(since) >= self.patience(severity, ctx) {
                RateRequest::Cut(self.cut_factor(severity))
            } else {
                RateRequest::Hold
            }
        } else {
            self.violated_since = None;
            // Smoothing hides the first sign of trouble. A pause costs little if
            // it was only noise, unlike a cut.
            let worst = severity.max(momentary);
            if worst >= HOLD_FROM {
                RateRequest::Hold
            } else if worst > SLOW_FROM {
                RateRequest::Slow((HOLD_FROM - worst) / (HOLD_FROM - SLOW_FROM))
            } else {
                RateRequest::Allow
            }
        };
        Evaluation {
            request,
            severity,
            momentary,
            violated: severity >= 1.0,
            healthy: severity < 1.0,
        }
    }

    fn observe_warmup(&mut self, ctx: &EvalContext) {
        self.source.watch(ctx);
        self.learn_limit(ctx);
    }

    fn settle(&mut self, before: f64, applied: f64) {
        if applied < 0.95 * before {
            self.source.rate_was_cut();
        }
    }

    fn decided(&mut self, _: f64, _: Option<&str>, bound: Option<Bound>, dt: Duration) {
        if let Limit::Known(limit) = self.limit {
            self.source.check_direction(bound, dt, limit);
        }
    }

    fn on_pause(&mut self) {
        self.source.pause();
    }

    fn on_resume(&mut self, now: Instant) {
        self.source.restart(now);
        self.smoother.reset();
        self.violated_since = None;
    }

    fn warnings(&self) -> Vec<String> {
        self.source.warnings()
    }

    fn state(&self) -> Vec<(String, f64)> {
        let mut state = vec![("severity".to_string(), self.last_severity)];
        if let Limit::Known(limit) = self.limit {
            state.push(("limit".into(), limit));
        }
        if let Some(value) = self.smoother.current() {
            state.push(("smoothed".into(), value));
        }
        state
    }

    fn actions(&self) -> &'static [&'static str] {
        &["set_threshold"]
    }

    fn apply_update(
        &mut self,
        action: &str,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        match action {
            "set_threshold" => {
                let threshold = super::positive_number(params, "threshold")?;
                let previous = match self.limit {
                    Limit::Known(limit) => Some(limit),
                    Limit::Pending { .. } => None,
                };
                self.limit = Limit::Known(threshold);
                self.violated_since = None;
                Ok(json!({
                    "ok": true,
                    "previous_threshold": previous,
                    "new_threshold": threshold,
                }))
            }
            other => Err(format!(
                "unknown action '{other}' for a threshold constraint; \
                 available: set_threshold"
            )),
        }
    }
}
