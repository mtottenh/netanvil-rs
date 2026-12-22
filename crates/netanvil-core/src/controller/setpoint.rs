//! Setpoint constraint: drive a metric to a target value.
//!
//! The law is a PID in velocity form on `u = ln(rate)`:
//!
//! ```text
//! u = ln(applied rate) + (q - q_applied) + ki * dt * e
//! q = kp * e + kd * de/dt          e = relative error
//! ```
//!
//! It starts from the rate that was really applied, so clamps, holds and other
//! constraints cannot wind it up. In the textbook form `q_applied` is simply the
//! previous `q`. That has a known weakness when another constraint or a growth
//! limit overrides the output: of a noisy `q`, the downward moves are applied
//! and the upward ones discarded, and the rate ratchets down. So `q_applied` is
//! the part of `q` that the applied rate really contains. What was overridden
//! stays available for the next window and is forgotten with the integral time
//! `kp / ki`. This is equivalent to a PI controller with external reset
//! feedback, the standard solution for override control.

use std::time::{Duration, Instant};

use netanvil_types::{GainsConfig, SetpointConstraintConfig, SignalDirection};
use serde_json::json;

use super::autotune::{fallback_gains, simc_gains, Gains, LoopTiming, Progress, StepTest};
use super::constraint::{Constraint, ConstraintClass, EvalContext, Evaluation, RateRequest};
use super::metric::{MetricSource, Reading};
use super::smoothing::Smoother;

/// Bounds of the relative error, so that one extreme value has limited effect.
const MIN_ERROR: f64 = -2.0;
const MAX_ERROR: f64 = 1.0;
/// Metric relative to target below which autotuning just lets the rate grow.
const APPROACH_FROM: f64 = 0.5;
/// Range in which the step test starts. It has to run near the setpoint because
/// the slope of a latency curve depends strongly on the load.
const TEST_FROM: f64 = 0.7;
const TEST_UP_TO: f64 = 1.15;
const MAX_TEST_ATTEMPTS: u32 = 3;
/// Strongest and gentlest cut when the rate overshoots before the gains are
/// known.
const OVERSHOOT_CUT: (f64, f64) = (0.5, 0.9);
/// Backoff when the signal is lost and configured to back off.
const LOST_SIGNAL_CUT: f64 = 0.5;

enum Mode {
    /// The gains are final.
    Tuned,
    /// Going towards the target to run a step test there, in the way of a
    /// threshold constraint, since there are no gains to use yet.
    Approach,
    Testing(StepTest),
}

/// Output of the last evaluation, until the applied rate is known.
struct Proposal {
    log_rate: f64,
    q: f64,
    dt: f64,
}

pub struct SetpointConstraint {
    id: String,
    source: MetricSource,
    smoother: Smoother,
    interval: Duration,
    target: f64,
    /// `None` until autotuning has ended.
    gains: Option<Gains>,
    /// Gains were derived from the target and must follow when it changes.
    auto: bool,
    mode: Mode,
    test_limit: Duration,
    attempts: u32,
    last_error: Option<f64>,
    q_applied: Option<f64>,
    proposal: Option<Proposal>,
    last_severity: f64,
}

impl SetpointConstraint {
    /// `config` must have passed `RateConfig::validate`.
    pub fn new(
        config: &SetpointConstraintConfig,
        smoother: Smoother,
        interval: Duration,
        now: Instant,
    ) -> Self {
        let (gains, mode, test_limit) = match config.gains {
            GainsConfig::Manual { kp, ki, kd } => {
                (Some(Gains { kp, ki, kd }), Mode::Tuned, Duration::ZERO)
            }
            GainsConfig::Auto {
                autotune_duration, ..
            } => (None, Mode::Approach, autotune_duration),
        };
        Self {
            id: config.id.clone(),
            source: MetricSource::new(config.metric.clone(), now),
            smoother,
            interval,
            target: config.target,
            auto: gains.is_none(),
            gains,
            mode,
            test_limit,
            attempts: 0,
            last_error: None,
            q_applied: None,
            proposal: None,
            last_severity: 0.0,
        }
    }

    fn timing(&self) -> LoopTiming {
        LoopTiming {
            interval: self.interval.as_secs_f64(),
            filter_time_constant: self.smoother.time_constant(),
            filter_dead_time: self.smoother.dead_time(),
        }
    }

    fn rises_with_rate(&self) -> bool {
        self.source.direction() == SignalDirection::HigherIsWorse
    }

    /// Forget the history of the error, e.g. because the target moved. The next
    /// proportional move is then relative to the next measurement.
    fn reset_history(&mut self) {
        self.last_error = None;
        self.q_applied = None;
        self.proposal = None;
    }

    fn give_up_tuning(&mut self, reason: &str, fallback: Gains) {
        tracing::warn!(
            constraint = %self.id,
            reason,
            kp = fallback.kp,
            ki = fallback.ki,
            "autotuning failed, using cautious gains"
        );
        self.gains = Some(fallback);
        self.mode = Mode::Tuned;
        self.reset_history();
    }

    /// Advance the step test by one window.
    fn run_test(&mut self, ctx: &EvalContext, ratio: Option<f64>) -> Option<RateRequest> {
        let fallback = fallback_gains(ctx.delay.saturating_sub(self.interval), &self.timing());
        let Mode::Testing(test) = &mut self.mode else {
            return None;
        };
        let limit = test.limit();
        let stepped = test.has_stepped();
        match test.observe(ctx.now, ctx.rate, ratio) {
            Progress::Running { rate } => return Some(RateRequest::Track(rate)),
            Progress::Done(model) => {
                let gains = simc_gains(&model, &self.timing());
                tracing::info!(constraint = %self.id, ?model, ?gains, "autotuning complete");
                self.gains = Some(gains);
                self.mode = Mode::Tuned;
                self.reset_history();
            }
            Progress::Interrupted(reason) if self.attempts + 1 < MAX_TEST_ATTEMPTS => {
                // Holding the rate for the baseline costs nothing, so that part
                // may be repeated as often as necessary.
                self.attempts += u32::from(stepped);
                tracing::info!(constraint = %self.id, reason, "autotuning interrupted, will retry");
                self.mode = Mode::Approach;
                self.reset_history();
            }
            Progress::Interrupted(reason) => self.give_up_tuning(reason, fallback),
            Progress::Failed(reason) => {
                // The response may just be later than the test could wait for.
                let slow = fallback_gains(limit / 2, &self.timing());
                self.give_up_tuning(reason, slow)
            }
        }
        None
    }

    /// What to do on the way to the target while the gains are not known.
    fn approach(&mut self, ctx: &EvalContext, raw: f64, smoothed: f64) -> Option<RateRequest> {
        if !matches!(self.mode, Mode::Approach) {
            return None;
        }
        // Progress towards the target: 1 is there, more is beyond it.
        let progress = |ratio: f64| {
            if self.rises_with_rate() {
                ratio
            } else {
                2.0 - ratio
            }
        };
        let (raw, smoothed) = (progress(raw), progress(smoothed));
        // The unsmoothed value shows a steep rise earlier.
        let ahead = raw.max(smoothed);
        if ahead < APPROACH_FROM {
            return Some(RateRequest::Allow);
        }
        if ahead < TEST_FROM {
            return Some(RateRequest::Slow(
                1.0 - 0.8 * (ahead - APPROACH_FROM) / (TEST_FROM - APPROACH_FROM),
            ));
        }
        if ahead <= TEST_UP_TO {
            self.mode = Mode::Testing(StepTest::new(
                ctx.rate,
                self.rises_with_rate(),
                ctx.now,
                ctx.delay,
                self.interval,
                self.test_limit,
            ));
            return Some(RateRequest::Hold);
        }
        let (strongest, gentlest) = OVERSHOOT_CUT;
        Some(RateRequest::Cut(
            (1.0 / self.last_severity).clamp(strongest, gentlest),
        ))
    }

    fn pid(&mut self, ctx: &EvalContext, ratio: f64) -> RateRequest {
        // Set by configuration, or whenever tuning ends.
        let Some(gains) = self.gains else {
            return RateRequest::Hold;
        };
        let error = match self.source.direction() {
            SignalDirection::HigherIsWorse => 1.0 - ratio,
            SignalDirection::LowerIsWorse => ratio - 1.0,
        }
        .clamp(MIN_ERROR, MAX_ERROR);
        let slope = match self.last_error {
            Some(last) if ctx.dt > 0.0 => (error - last) / ctx.dt,
            _ => 0.0,
        };
        self.last_error = Some(error);

        let q = gains.kp * error + gains.kd * slope;
        let q_applied = self.q_applied.unwrap_or(q);
        let log_rate = ctx.rate.ln() + (q - q_applied) + gains.ki * ctx.dt * error;
        self.proposal = Some(Proposal {
            log_rate,
            q,
            dt: ctx.dt,
        });
        RateRequest::Track(log_rate.exp())
    }
}

impl Constraint for SetpointConstraint {
    fn id(&self) -> &str {
        &self.id
    }

    fn class(&self) -> ConstraintClass {
        ConstraintClass::OperatingPoint
    }

    fn signal_lag(&self) -> Duration {
        self.smoother.lag()
    }

    fn evaluate(&mut self, ctx: &EvalContext) -> Evaluation {
        self.proposal = None;
        let raw = match self.source.read(ctx) {
            Reading::Value(value) => {
                // Bound the value to where the error saturates anyway.
                (value / self.target).clamp(0.0, 1.0 - MIN_ERROR)
            }
            Reading::Gap => {
                // A running step test tolerates missing windows.
                let request = self.run_test(ctx, None).unwrap_or(RateRequest::Hold);
                return Evaluation {
                    request,
                    ..Evaluation::hold_without_data(self.last_severity)
                };
            }
            Reading::Lost(behavior) => {
                self.smoother.reset();
                self.reset_history();
                if matches!(self.mode, Mode::Testing(_)) {
                    self.mode = Mode::Approach;
                }
                return super::lost_signal(behavior, LOST_SIGNAL_CUT);
            }
        };
        let smoothed = self.smoother.smooth(raw);
        self.last_severity = match self.source.direction() {
            SignalDirection::HigherIsWorse => smoothed,
            SignalDirection::LowerIsWorse => 1.0 / smoothed.max(0.1),
        };

        let request = self
            .run_test(ctx, Some(raw))
            .or_else(|| self.approach(ctx, raw, smoothed))
            .unwrap_or_else(|| self.pid(ctx, smoothed));
        Evaluation {
            request,
            severity: self.last_severity,
            violated: matches!(request, RateRequest::Cut(_)),
            // Tracking moves around the target; well beyond it is not healthy.
            healthy: self.last_severity < 1.25,
        }
    }

    fn settle(&mut self, applied: f64) {
        let (Some(proposal), Some(gains)) = (self.proposal.take(), self.gains) else {
            return;
        };
        let overridden = proposal.log_rate - applied.ln();
        let remembered = if gains.kp > 0.0 {
            overridden * (-proposal.dt * gains.ki / gains.kp).exp()
        } else {
            0.0
        };
        self.q_applied = Some(proposal.q - remembered);
    }

    fn on_resume(&mut self, now: Instant) {
        self.source.reset_age(now);
        self.smoother.reset();
        self.reset_history();
        if matches!(self.mode, Mode::Testing(_)) {
            self.mode = Mode::Approach;
        }
    }

    fn state(&self) -> Vec<(String, f64)> {
        let mut state = vec![
            ("severity".to_string(), self.last_severity),
            ("target".into(), self.target),
            (
                "tuning".into(),
                if matches!(self.mode, Mode::Tuned) {
                    0.0
                } else {
                    1.0
                },
            ),
        ];
        if let Some(ratio) = self.smoother.current() {
            state.push(("smoothed".into(), ratio * self.target));
        }
        if let Some(gains) = self.gains {
            state.push(("kp".into(), gains.kp));
            state.push(("ki".into(), gains.ki));
            state.push(("kd".into(), gains.kd));
        }
        state
    }

    fn actions(&self) -> &'static [&'static str] {
        &["set_target", "set_gains"]
    }

    fn apply_update(
        &mut self,
        action: &str,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        match action {
            "set_target" => {
                let target = super::positive_number(params, "target")?;
                let previous = std::mem::replace(&mut self.target, target);
                if let (true, Some(gains)) = (self.auto, self.gains.as_mut()) {
                    // The measured gain was relative to the old target.
                    gains.kp *= target / previous;
                    gains.ki *= target / previous;
                }
                // The smoother holds values relative to the old target.
                self.smoother.reset();
                self.reset_history();
                if matches!(self.mode, Mode::Testing(_)) {
                    self.mode = Mode::Approach;
                }
                Ok(json!({
                    "ok": true,
                    "previous_target": previous,
                    "new_target": target,
                }))
            }
            "set_gains" => {
                let kp = super::non_negative_number(params, "kp")?;
                let ki = super::positive_number(params, "ki")?;
                let kd = super::non_negative_number(params, "kd")?;
                self.gains = Some(Gains { kp, ki, kd });
                self.auto = false;
                self.mode = Mode::Tuned;
                self.reset_history();
                Ok(json!({
                    "ok": true,
                    "new_gains": { "kp": kp, "ki": ki, "kd": kd },
                }))
            }
            other => Err(format!(
                "unknown action '{other}' for a setpoint constraint; \
                 available: set_target, set_gains"
            )),
        }
    }
}
