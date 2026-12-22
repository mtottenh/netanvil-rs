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

use netanvil_types::{
    GainsConfig, SetpointConstraintConfig, SignalDirection, SmootherConfig, POLICY_TICK,
};
use serde_json::json;

use super::autotune::{fallback_gains, simc_gains, Gains, LoopTiming, Progress, StepTest};
use super::constraint::{Constraint, ConstraintClass, EvalContext, Evaluation, RateRequest};
use super::growth::growth_ticks;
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
const OVERSHOOT_CUT: (f64, f64) = (0.5, 0.8);
/// Growth in ln(rate) per feedback delay on the way to the target. This is how
/// far the rate can overshoot before the metric shows it.
const APPROACH_PACE: f64 = 0.4;
/// Range of steps in ln(rate) on the way back to the target after an overshoot.
const MIN_RETURN_STEP: f64 = 0.1;
const MAX_RETURN_STEP: f64 = 0.5;
/// Reaction of the metric to the rate, as exponent, that these steps assume:
/// upwards one that is hardly ever exceeded, so as not to overshoot again.
const MAX_ELASTICITY: f64 = 5.0;
const TYPICAL_ELASTICITY: f64 = 2.0;
/// The metric begins to fall after the dead time. It has mostly followed after
/// this many times as long.
const SETTLING: f64 = 1.5;
/// Metric relative to target that is too much even for a single noisy window.
const FAR_BEYOND: f64 = 1.5;
/// Limit of the metric relative to target while the gains are not known. Higher
/// than the error of the control law needs, to see when an overshoot recedes.
const MAX_OVERSHOOT: f64 = 10.0;
/// Where to go after an overshoot, relative to the rate that is estimated to
/// have hit the target.
const BELOW_CROSSING: f64 = 0.95;
/// Drop of the metric from its peak that is the effect of a cut and not noise.
const FALLEN: f64 = 0.9;
/// Longest time between two cuts of an overshoot that does not recede.
const MAX_WAIT: Duration = Duration::from_secs(600);
/// Longest gap between two values that is integrated over. The error in the rest
/// of a longer gap is anyone's guess.
const MAX_GAP: Duration = POLICY_TICK.saturating_mul(3);
/// Backoff when the signal is lost and configured to back off.
const LOST_SIGNAL_CUT: f64 = 0.5;

enum Mode {
    /// The gains are final.
    Tuned,
    /// Going towards the target to run a step test there, in the way of a
    /// threshold constraint, since there are no gains to use yet.
    Approach,
    Testing(StepTest),
    /// The gains are known. Leaving the test rate for one near the target, and
    /// waiting until the metric shows it. The metric still reflects the test
    /// rate; control on that basis would overshoot.
    Returning {
        rate: f64,
        /// Pulled in once the rate is reached. Something else may prevent that,
        /// and control must start anyway.
        until: Instant,
        reached: bool,
    },
}

/// What is learned on the way to the target.
///
/// The feedback delay the arbiter assumes covers what it can know: the control
/// interval and the latency. A signal may lag by more. The first sign of that is
/// an overshoot, and how long it takes to go away tells the delay.
#[derive(Default)]
struct Approach {
    /// Measured delay, zero until there was an overshoot.
    delay: Duration,
    /// When the metric went past the target.
    crossed: Option<Instant>,
    overshoot: Option<Overshoot>,
    /// After an overshoot: the highest rate to go to, before looking at the
    /// metric again.
    goal: Option<f64>,
    /// When the rate last changed.
    moved: Option<Instant>,
}

struct Overshoot {
    /// When the first cut took effect.
    cut_at: Option<Instant>,
    /// The next cut, if the metric does not fall until then.
    next_cut: Instant,
    wait: Duration,
    peak: f64,
    /// Median of the latest windows. The configured smoothing may be slow, which
    /// would add to the measured delay.
    recent: Smoother,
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
    approach: Approach,
    test_limit: Duration,
    attempts: u32,
    /// Time and value of the last measured error.
    last_error: Option<(Instant, f64)>,
    q_applied: Option<f64>,
    proposal: Option<Proposal>,
    last_severity: f64,
    now: Instant,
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
            approach: Approach::default(),
            test_limit,
            attempts: 0,
            last_error: None,
            q_applied: None,
            proposal: None,
            last_severity: 0.0,
            now,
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

    /// Use `gains` from now on. After a step test, go to `rate` first, which is
    /// at or near the target.
    fn finish_tuning(&mut self, ctx: &EvalContext, gains: Gains, rate: Option<f64>) {
        self.gains = Some(gains);
        self.mode = match rate {
            Some(rate) => Mode::Returning {
                rate,
                until: ctx.now + self.delay(ctx) * 3,
                reached: false,
            },
            None => Mode::Tuned,
        };
        self.reset_history();
    }

    /// The rate or the target changed, or the signal was lost, while it was
    /// being measured how the metric follows the rate.
    fn abort_test(&mut self) {
        match self.mode {
            Mode::Testing(_) => self.mode = Mode::Approach,
            Mode::Returning { .. } => self.mode = Mode::Tuned,
            Mode::Tuned | Mode::Approach => {}
        }
        // The crossing was that of the old target, or happened before a break.
        self.approach.crossed = None;
        self.approach.overshoot = None;
        self.approach.goal = None;
    }

    fn give_up_tuning(
        &mut self,
        ctx: &EvalContext,
        reason: &str,
        dead_time: Duration,
        base_rate: Option<f64>,
    ) {
        let gains = fallback_gains(dead_time, &self.timing());
        tracing::warn!(
            constraint = %self.id,
            reason,
            kp = gains.kp,
            ki = gains.ki,
            "autotuning failed, using cautious gains"
        );
        self.finish_tuning(ctx, gains, base_rate);
    }

    /// Time until the smoothed metric shows a change, as far as known.
    fn delay(&self, ctx: &EvalContext) -> Duration {
        (ctx.delay + self.smoother.lag()).max(self.approach.delay)
    }

    /// Advance the step test by one window.
    fn run_test(&mut self, ctx: &EvalContext, ratio: Option<f64>) -> Option<RateRequest> {
        let overshooting = self
            .smoother
            .current()
            .is_some_and(|v| self.beyond_target(v) > TEST_UP_TO);
        let dead_time = ctx
            .delay
            .max(self.approach.delay)
            .saturating_sub(self.interval);
        let Mode::Testing(test) = &mut self.mode else {
            return None;
        };
        let progress = if !test.has_stepped() && overshooting {
            Progress::Interrupted("the metric went past the target")
        } else {
            test.observe(ctx.now, ctx.rate, ratio)
        };
        let waited = test.waited(ctx.now);
        let base_rate = test.has_stepped().then_some(test.base_rate());
        match progress {
            Progress::Running { rate } => return Some(RateRequest::Track(rate)),
            Progress::Done(model) => {
                let rate = test.target_rate(&model);
                let gains = simc_gains(&model, &self.timing());
                tracing::info!(constraint = %self.id, ?model, ?gains, "autotuning complete");
                self.finish_tuning(ctx, gains, Some(rate));
            }
            Progress::Interrupted(reason) if self.attempts + 1 < MAX_TEST_ATTEMPTS => {
                // Holding the rate for the baseline costs nothing, so that part
                // may be repeated as often as necessary.
                self.attempts += u32::from(base_rate.is_some());
                tracing::info!(constraint = %self.id, reason, "autotuning interrupted, will retry");
                self.mode = Mode::Approach;
                self.reset_history();
            }
            // Whatever interrupted the test may still be going on, so there is
            // no going back to its rate.
            Progress::Interrupted(reason) => self.give_up_tuning(ctx, reason, dead_time, None),
            Progress::Failed(reason) => {
                // The response may just be later or slower than the test could
                // wait for.
                self.give_up_tuning(ctx, reason, dead_time.max(waited / 2), base_rate)
            }
        }
        None
    }

    /// After the step test, go back to the target.
    fn go_back(&mut self, ctx: &EvalContext, raw: f64) -> Option<RateRequest> {
        let delay = self.delay(ctx);
        let Mode::Returning {
            rate,
            until,
            reached,
        } = &mut self.mode
        else {
            return None;
        };
        let rate = *rate;
        if !*reached && (ctx.rate / rate - 1.0).abs() < 0.01 {
            *reached = true;
            *until = (*until).min(ctx.now + delay);
        }
        if ctx.now >= *until || self.beyond_target(raw) > TEST_UP_TO {
            self.mode = Mode::Tuned;
            return None;
        }
        Some(RateRequest::Track(rate))
    }

    /// Progress towards the target of a metric relative to it: 1 is there, more
    /// is beyond it.
    fn beyond_target(&self, ratio: f64) -> f64 {
        if self.rises_with_rate() {
            ratio
        } else {
            2.0 - ratio
        }
    }

    /// What to do on the way to the target while the gains are not known.
    fn approach(&mut self, ctx: &EvalContext, raw: f64, smoothed: f64) -> Option<RateRequest> {
        let (raw, smoothed) = (self.beyond_target(raw), self.beyond_target(smoothed));
        // The unsmoothed value shows a steep rise earlier.
        let ahead = raw.max(smoothed);
        if ahead >= 1.0 {
            self.approach.crossed.get_or_insert(ctx.now);
        } else if self.approach.overshoot.is_none() {
            self.approach.crossed = None;
        }
        if !matches!(self.mode, Mode::Approach) {
            return None;
        }
        if self.approach.overshoot.is_some() {
            return Some(self.recover(ctx, raw));
        }

        let delay = self.delay(ctx);
        if let Some(goal) = self.approach.goal {
            // There was an overshoot. Only the metric that belongs to the
            // present rate counts, and what it shows until then is old news.
            let reached = (ctx.rate / goal - 1.0).abs() < 0.01;
            if !reached && (ctx.rate > goal || ahead < 1.0) {
                return Some(RateRequest::Track(goal));
            }
            let moved = self.approach.moved;
            if moved.is_some_and(|t| ctx.now.duration_since(t) < delay) {
                return Some(RateRequest::Hold);
            }
            let step = if smoothed > TEST_UP_TO {
                -smoothed.ln() / TYPICAL_ELASTICITY
            } else if ahead < TEST_FROM {
                (-ahead.max(0.01).ln() / MAX_ELASTICITY).max(MIN_RETURN_STEP)
            } else {
                return Some(self.start_test(ctx));
            };
            let goal = ctx.rate * step.clamp(-MAX_RETURN_STEP, MAX_RETURN_STEP).exp();
            self.approach.goal = Some(goal);
            return Some(RateRequest::Track(goal));
        }
        if smoothed > TEST_UP_TO || ahead > FAR_BEYOND {
            self.approach.overshoot = Some(Overshoot {
                cut_at: None,
                next_cut: ctx.now,
                wait: delay * 2,
                peak: 0.0,
                recent: Smoother::new(&SmootherConfig::Median { size: 3 }, POLICY_TICK),
            });
            return Some(self.recover(ctx, raw));
        }
        if smoothed >= TEST_FROM || raw >= 1.0 {
            return Some(self.start_test(ctx));
        }

        let near = ((ahead - APPROACH_FROM) / (TEST_FROM - APPROACH_FROM)).clamp(0.0, 1.0);
        let pace = APPROACH_PACE * (1.0 - 0.8 * near);
        let step = pace * growth_ticks(ctx.dt) * POLICY_TICK.as_secs_f64() / delay.as_secs_f64();
        Some(RateRequest::Track(ctx.rate * step.exp()))
    }

    fn start_test(&mut self, ctx: &EvalContext) -> RateRequest {
        self.mode = Mode::Testing(StepTest::new(
            ctx.rate,
            self.rises_with_rate(),
            ctx.now,
            // The test looks at the metric before smoothing.
            ctx.delay.max(self.approach.delay),
            self.interval,
            self.test_limit,
        ));
        RateRequest::Hold
    }

    /// The rate went past the target: cut it, and learn from the time until the
    /// metric falls which rate would have been right.
    fn recover(&mut self, ctx: &EvalContext, raw: f64) -> RateRequest {
        let Some(overshoot) = &mut self.approach.overshoot else {
            return RateRequest::Hold;
        };
        let recent = overshoot.recent.smooth(raw);
        overshoot.peak = overshoot.peak.max(recent);
        if let Some(cut_at) = overshoot.cut_at {
            if recent < overshoot.peak * FALLEN {
                let delay = ctx.now.duration_since(cut_at);
                self.approach.delay = delay.mul_f64(SETTLING);
                let crossing_rate = self
                    .approach
                    .crossed
                    .and_then(|t| ctx.history.rate_before(t, delay));
                self.approach.goal = Some(crossing_rate.unwrap_or(ctx.rate) * BELOW_CROSSING);
                self.approach.overshoot = None;
                tracing::info!(
                    constraint = %self.id,
                    delay_secs = delay.as_secs_f64(),
                    crossing_rate,
                    "overshoot ended"
                );
                return RateRequest::Hold;
            }
        }
        if ctx.now < overshoot.next_cut {
            return RateRequest::Hold;
        }
        let (strongest, gentlest) = OVERSHOOT_CUT;
        RateRequest::Cut((1.0 / raw).clamp(strongest, gentlest))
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
        // The metric need not have a value in every window.
        let (slope, dt) = match self.last_error {
            Some((at, last)) if at < ctx.now => {
                let gap = ctx.now.duration_since(at);
                (
                    (error - last) / gap.as_secs_f64(),
                    gap.min(MAX_GAP).as_secs_f64().max(ctx.dt),
                )
            }
            _ => (0.0, ctx.dt),
        };
        self.last_error = Some((ctx.now, error));

        let q = gains.kp * error + gains.kd * slope;
        let q_applied = self.q_applied.unwrap_or(q);
        let log_rate = ctx.rate.ln() + (q - q_applied) + gains.ki * dt * error;
        self.proposal = Some(Proposal { log_rate, q, dt });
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
        self.now = ctx.now;
        let raw = match self.source.read(ctx, None) {
            Reading::Value(value) => {
                // Bound the value to where the error saturates anyway.
                let most = match self.gains {
                    Some(_) => 1.0 - MIN_ERROR,
                    None => MAX_OVERSHOOT,
                };
                (value / self.target).clamp(0.0, most)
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
                self.abort_test();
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
            .or_else(|| self.go_back(ctx, raw))
            .or_else(|| self.approach(ctx, raw, smoothed))
            .unwrap_or_else(|| self.pid(ctx, smoothed));
        Evaluation {
            request,
            severity: self.last_severity,
            momentary: self.last_severity,
            violated: self.approach.overshoot.is_some(),
            // Tracking moves around the target; well beyond it is not healthy.
            healthy: self.last_severity < 1.25,
        }
    }

    fn settle(&mut self, before: f64, applied: f64) {
        if (applied / before - 1.0).abs() > 0.001 {
            self.approach.moved = Some(self.now);
        }
        if let Some(overshoot) = &mut self.approach.overshoot {
            // The arbiter may have reasons not to cut, or cut on its own.
            if applied < 0.95 * before {
                overshoot.cut_at.get_or_insert(self.now);
                overshoot.next_cut = self.now + overshoot.wait;
                overshoot.wait = overshoot.wait.mul_f64(1.5).min(MAX_WAIT);
            }
        }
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
        self.source.restart(now);
        self.smoother.reset();
        self.reset_history();
        self.abort_test();
    }

    fn state(&self) -> Vec<(String, f64)> {
        let mut state = vec![
            ("severity".to_string(), self.last_severity),
            ("target".into(), self.target),
            (
                "tuning".into(),
                if matches!(self.mode, Mode::Tuned | Mode::Returning { .. }) {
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
                self.abort_test();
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
