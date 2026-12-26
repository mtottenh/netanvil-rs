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

use netanvil_types::old_format::OLD_GAINS;
use netanvil_types::{
    GainsConfig, SetpointConstraintConfig, SignalDirection, SmootherConfig, POLICY_TICK,
};
use serde_json::json;

use super::attainment::{Attainment, Miss};
use super::autotune::{fallback_gains, simc_gains, Gains, LoopTiming, Progress, StepTest};
use super::constraint::{Constraint, ConstraintClass, EvalContext, Evaluation, RateRequest};
use super::growth::growth_ticks;
use super::metric::{MetricSource, Reading, Unknown};
use super::smoothing::Smoother;
use super::wrong_way::Bound;

/// Bounds of the relative error, so that one extreme value has limited effect.
const MIN_ERROR: f64 = -2.0;
const MAX_ERROR: f64 = 1.0;
/// Part of the way to the target, from the lowest value of the metric, up to
/// which autotuning just lets the rate grow.
const APPROACH_FROM: f64 = 0.5;
/// Part of the way from which the step test starts. It has to run near the
/// setpoint because the slope of a latency curve depends strongly on the load.
const TEST_FROM: f64 = 0.7;
/// Metric relative to target up to which the step test starts.
const TEST_UP_TO: f64 = 1.15;
/// How much higher the rate is for the next step test if the metric did not
/// depend on the rate in the last one.
const FLAT_STEP: f64 = 1.5;
const MAX_TEST_ATTEMPTS: u32 = 3;
/// Outages look like overshoots, so allow for some.
const MAX_OVERSHOOTS: u32 = 4;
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
/// How long the arbiter may take to reach a rate, at least.
const GOAL_PATIENCE: Duration = POLICY_TICK.saturating_mul(20);
/// Metric relative to target that is too much even for a single noisy window.
const FAR_BEYOND: f64 = 1.5;
/// Limit of the metric relative to target while the gains are not known. Higher
/// than the error of the control law needs, to see when an overshoot recedes.
const MAX_OVERSHOOT: f64 = 10.0;
/// Where to go after an overshoot, relative to the rate that is estimated to
/// have hit the target.
const BELOW_CROSSING: f64 = 0.95;
/// Part of the way to the target below which a metric is as good as it gets.
const SATURATED: f64 = 0.1;
/// That is only known if it was measured at a rate this much lower.
const MUCH_LOWER: f64 = 0.7;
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
    /// Lowest smoothed metric relative to the target. If it is high, that alone
    /// does not mean that the rate is near the right one.
    lowest: Option<f64>,
    /// The rate from which it started.
    first_rate: Option<f64>,
    /// No step test below this rate, as the metric does not depend on it there.
    flat_until: f64,
    /// When the metric went past the target.
    crossed: Option<Instant>,
    overshoot: Option<Overshoot>,
    /// The rate that made the metric go past the target, unless it turned out to
    /// be fine since.
    too_high: Option<f64>,
    /// How many there were.
    overshoots: u32,
    /// After an overshoot: the highest rate to go to, before looking at the
    /// metric again.
    goal: Option<Goal>,
    /// When the rate last changed.
    moved: Option<Instant>,
    /// The rate up to which it may grow until the next value. A signal need not
    /// have one in every window.
    grow_to: Option<f64>,
}

impl Approach {
    /// Where the way to the target begins.
    fn start(&self) -> f64 {
        self.lowest.unwrap_or(0.0).clamp(0.0, 0.95)
    }
}

#[derive(Clone, Copy)]
struct Goal {
    rate: f64,
    /// Chosen because the metric was still far away from the target.
    up: bool,
    /// From there, continue as if nothing had happened.
    last: bool,
    /// It counts as reached from then on. The lowest permitted rate may be
    /// higher.
    until: Instant,
}

struct Overshoot {
    /// When the first cut took effect.
    cut_at: Option<Instant>,
    /// The next cut, if the metric does not fall until then.
    next_cut: Instant,
    wait: Duration,
    peak: f64,
    /// Requests got no answer at all.
    unanswered: bool,
    /// Median of the latest windows. The configured smoothing may be slow, which
    /// would add to the measured delay.
    recent: Smoother,
}

struct Measured {
    target: f64,
    gains: Gains,
    /// Gains that are low enough at any target.
    cautious: Gains,
}

/// Output of the last evaluation, until the applied rate is known.
struct Proposal {
    log_rate: f64,
    q: f64,
    dt: f64,
}

/// The last measured error.
struct LastError {
    at: Instant,
    error: f64,
    /// Seconds since then in which the rate was held because the error is unknown.
    waited: f64,
}

pub struct SetpointConstraint {
    id: String,
    source: MetricSource,
    smoother: Smoother,
    interval: Duration,
    target: f64,
    /// `None` until autotuning has ended.
    gains: Option<Gains>,
    /// The gains that were measured, which must follow when the target changes.
    measured: Option<Measured>,
    mode: Mode,
    approach: Approach,
    test_limit: Duration,
    attempts: u32,
    last_error: Option<LastError>,
    q_applied: Option<f64>,
    proposal: Option<Proposal>,
    last_severity: f64,
    /// Latest value of the metric as it was read.
    last_value: f64,
    /// The rate that is applied, unless it is held or no window was evaluated yet,
    /// and whether it cannot go further.
    applied: Option<f64>,
    bound: Option<Bound>,
    attainment: Attainment,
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
            GainsConfig::Manual { kp, ki_per_s, kd_s } => {
                let gains = Gains {
                    kp,
                    ki: ki_per_s,
                    kd: kd_s,
                };
                (Some(gains), Mode::Tuned, Duration::ZERO)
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
            measured: None,
            gains,
            mode,
            approach: Approach::default(),
            test_limit,
            attempts: 0,
            last_error: None,
            q_applied: None,
            proposal: None,
            last_severity: 0.0,
            last_value: 0.0,
            applied: None,
            bound: None,
            attainment: Attainment::default(),
            now,
        }
    }

    fn timing(&self) -> LoopTiming {
        LoopTiming {
            interval: self.source.spacing(self.interval).as_secs_f64(),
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
        self.measured = Some(Measured {
            target: self.target,
            gains,
            cautious: self.cautious_gains(ctx, self.approach.delay.saturating_sub(self.interval)),
        });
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

    /// Factor for gains that were measured at another target.
    ///
    /// The closer a queue is to its capacity, the more its latency depends on
    /// the rate: relative to the target, about in proportion to the target. The
    /// same goes for how much of something is left. Other metrics react the same
    /// way everywhere, and gains that are too low only make the rate follow more
    /// slowly. So a target that needs a higher rate lowers the gains, and one
    /// that needs a lower rate does not raise them.
    fn ease(&self, measured_at: f64) -> f64 {
        let further = match self.source.direction() {
            SignalDirection::HigherIsWorse => self.target / measured_at,
            SignalDirection::LowerIsWorse => measured_at / self.target,
        };
        1.0 / further.max(1.0)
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
        self.approach.grow_to = None;
    }

    /// The error in the sense of the control law: positive if the rate may rise.
    fn error(&self, ratio: f64) -> f64 {
        match self.source.direction() {
            SignalDirection::HigherIsWorse => 1.0 - ratio,
            SignalDirection::LowerIsWorse => ratio - 1.0,
        }
        .clamp(MIN_ERROR, MAX_ERROR)
    }

    /// Why the rate at the end of the test need not be the right one.
    fn not_there(&self) -> Option<String> {
        let rate = self.applied?;
        let (id, target) = (&self.id, self.target);
        let miss = self.attainment.miss(id);
        if let Some(Miss::Worse { error, was_better }) = miss {
            let hint = match was_better {
                true => "",
                false => "; it may be out of reach even without load",
            };
            return Some(format!(
                "the setpoint '{id}' was not reached: at the end, at {rate:.0} rps, the metric was \
                 {:.0}% worse than the target of {target} on average{hint}",
                100.0 * error
            ));
        }
        if self.bound == Some(Bound::Highest) {
            return None;
        }
        match miss {
            Some(Miss::Better {
                error,
                kept_by: Some(other),
            }) => Some(format!(
                "limit '{other}' kept the rate below what the setpoint '{id}' would allow: at the \
                 end, at {rate:.0} rps, the metric was {:.0}% better than the target of {target} \
                 on average",
                100.0 * error
            )),
            _ if matches!(self.mode, Mode::Approach | Mode::Testing(_)) => Some(format!(
                "the gains of the setpoint '{id}' were still being tuned at the end; the rate of \
                 {rate:.0} rps may be far below the right one"
            )),
            Some(Miss::Better { error, .. }) => Some(format!(
                "the setpoint '{id}' was not reached: at the end, the metric was {:.0}% better than \
                 the target of {target} on average; the rate of {rate:.0} rps may be too low",
                100.0 * error
            )),
            _ => None,
        }
    }

    fn cautious_gains(&self, ctx: &EvalContext, dead_time: Duration) -> Gains {
        let known = ctx.delay.saturating_sub(self.interval);
        fallback_gains(known, dead_time.max(known), &self.timing())
    }

    fn give_up_tuning(
        &mut self,
        ctx: &EvalContext,
        reason: &str,
        dead_time: Duration,
        base_rate: Option<f64>,
    ) {
        let gains = self.cautious_gains(ctx, dead_time);
        tracing::warn!(
            constraint = %self.id,
            reason,
            kp = gains.kp,
            ki = gains.ki,
            "autotuning failed, using cautious gains"
        );
        self.finish_tuning(ctx, gains, base_rate);
    }

    /// There is no rate at which the metric stays near the target for long enough
    /// to measure anything, which is typical for queues.
    fn give_up_steep(&mut self, ctx: &EvalContext, rate: f64) {
        let reason = "the metric hardly changes before it goes past the target";
        let dead_time = self.approach.delay.saturating_sub(self.interval);
        self.approach.goal = None;
        self.give_up_tuning(ctx, reason, dead_time, Some(rate));
    }

    /// Time until the smoothed metric shows a change, as far as known.
    fn delay(&self, ctx: &EvalContext) -> Duration {
        (ctx.delay + self.signal_lag()).max(self.approach.delay)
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
        let start = self.approach.start();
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
        let (test_base, before_step) = (test.base_rate(), test.before_step());
        match progress {
            Progress::Running { rate } => return Some(RateRequest::Track(rate)),
            Progress::Done(model) => {
                let after_step = test.after_step(&model);
                let rate = test.target_rate(&model);
                let mut gains = simc_gains(&model, &self.timing());
                // If the metric fell to where it always is at low rates, it may
                // have done so long before the end of the step. Then the response
                // is steeper than it looks.
                let after = self.beyond_target(after_step);
                let first_rate = self.approach.first_rate.unwrap_or(ctx.rate);
                let known_from_below = first_rate < MUCH_LOWER * ctx.rate;
                if known_from_below && after < start + SATURATED * (1.0 - start) {
                    let cautious = self.cautious_gains(ctx, dead_time);
                    gains.kp = gains.kp.min(cautious.kp);
                    gains.ki = gains.ki.min(cautious.ki);
                }
                tracing::info!(constraint = %self.id, ?model, ?gains, "autotuning complete");
                self.finish_tuning(ctx, gains, Some(rate));
            }
            Progress::Interrupted(reason) if self.attempts + 1 < MAX_TEST_ATTEMPTS => {
                // A queue near its capacity never holds still, so interruptions
                // before the step count as well.
                self.attempts += 1;
                tracing::info!(constraint = %self.id, reason, "autotuning interrupted, will retry");
                self.mode = Mode::Approach;
                self.reset_history();
            }
            // Whatever interrupted the test may still be going on, so there is
            // no going back to its rate.
            Progress::Interrupted(reason) => self.give_up_tuning(ctx, reason, dead_time, None),
            // The metric is as good as it gets, and the target is close to that.
            // It will respond at a higher rate. If it did get worse on the way,
            // it does respond, but slowly.
            Progress::Flat
                if self.beyond_target(before_step) < start + APPROACH_FROM * (1.0 - start) =>
            {
                self.approach.flat_until = ctx.rate.max(test_base) * FLAT_STEP;
                tracing::info!(
                    constraint = %self.id,
                    next_test_from = self.approach.flat_until,
                    "the metric does not depend on the rate yet"
                );
                self.mode = Mode::Approach;
                self.reset_history();
            }
            Progress::Flat => {
                let reason = "the metric does not respond to the rate";
                self.give_up_tuning(ctx, reason, dead_time.max(waited / 2), base_rate)
            }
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
        if ahead < 1.0 && self.approach.too_high.is_some_and(|r| ctx.rate > r * 1.1) {
            self.approach.too_high = None;
        }
        self.approach.first_rate.get_or_insert(ctx.rate);
        let lowest = self.approach.lowest.unwrap_or(smoothed).min(smoothed);
        self.approach.lowest = Some(lowest);
        let start = self.approach.start();
        let on_the_way = |value: f64| (value - start) / (1.0 - start);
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

        self.approach.grow_to = None;
        let delay = self.delay(ctx);
        let too_flat = ahead < 1.0 && ctx.rate < 0.99 * self.approach.flat_until;
        if let Some(goal) = self.approach.goal {
            let Goal { rate, up, .. } = goal;
            // There was an overshoot. Only the metric that belongs to the
            // present rate counts, and what it shows until then is old news.
            let reached = (ctx.rate / rate - 1.0).abs() < 0.01 || ctx.now >= goal.until;
            if !reached && (ctx.rate > rate || ahead < 1.0) {
                return Some(RateRequest::Track(rate));
            }
            if goal.last && on_the_way(ahead) < TEST_FROM {
                self.approach.goal = None;
                return Some(RateRequest::Hold);
            }
            // Smoothing hides a rise, not that everything is still fine.
            let wait = match on_the_way(ahead) < TEST_FROM {
                true => ctx.delay.max(self.approach.delay),
                false => delay,
            };
            let moved = self.approach.moved;
            if moved.is_some_and(|t| ctx.now.duration_since(t) < wait) {
                return Some(RateRequest::Hold);
            }
            if up && smoothed > TEST_UP_TO {
                // One step that no moderate reaction would take past the target.
                let crossed = self.approach.crossed.unwrap_or(ctx.now);
                let rate = ctx.history.rate_before(crossed, ctx.delay);
                let rate = rate.unwrap_or(ctx.rate) * BELOW_CROSSING;
                self.give_up_steep(ctx, rate);
                return Some(RateRequest::Hold);
            }
            let step = if smoothed > TEST_UP_TO {
                -smoothed.ln() / TYPICAL_ELASTICITY
            } else if on_the_way(ahead) < TEST_FROM || too_flat {
                (-ahead.max(0.01).ln() / MAX_ELASTICITY).max(MIN_RETURN_STEP)
            } else {
                return Some(self.start_test(ctx));
            };
            let mut rate = ctx.rate * step.clamp(-MAX_RETURN_STEP, MAX_RETURN_STEP).exp();
            if let Some(too_high) = self
                .approach
                .too_high
                .filter(|r| step > 0.0 && ctx.rate < *r)
            {
                // Not much beyond what was too much before.
                rate = rate.min(too_high * 1.05);
            }
            self.approach.goal = Some(Goal {
                rate,
                up: step > 0.0,
                last: false,
                until: ctx.now + GOAL_PATIENCE.max(delay * 3),
            });
            return Some(RateRequest::Track(rate));
        }
        if smoothed > TEST_UP_TO || ahead > FAR_BEYOND {
            self.approach.overshoot = Some(Overshoot {
                cut_at: None,
                next_cut: ctx.now,
                wait: delay * 2,
                peak: 0.0,
                unanswered: false,
                recent: Smoother::new(&SmootherConfig::Median { size: 3 }, POLICY_TICK),
            });
            return Some(self.recover(ctx, raw));
        }
        if raw >= 1.0 || on_the_way(smoothed) >= TEST_FROM && !too_flat {
            return Some(self.start_test(ctx));
        }

        let near = (on_the_way(ahead) - APPROACH_FROM) / (TEST_FROM - APPROACH_FROM);
        let near = if too_flat { 0.0 } else { near.clamp(0.0, 1.0) };
        let pace = APPROACH_PACE * (1.0 - 0.8 * near);
        self.approach.grow_to = Some(ctx.rate * pace.exp());
        Some(self.grow(ctx, pace, delay))
    }

    /// Grow by `pace` in ln(rate) per `delay`.
    fn grow(&self, ctx: &EvalContext, pace: f64, delay: Duration) -> RateRequest {
        let step = pace * growth_ticks(ctx.dt) * POLICY_TICK.as_secs_f64() / delay.as_secs_f64();
        RateRequest::Track(ctx.rate * step.exp())
    }

    /// The metric has no value in this window, but is not lost.
    fn bridge_gap(&mut self, ctx: &EvalContext) -> RateRequest {
        // A running step test tolerates missing windows.
        if let Some(request) = self.run_test(ctx, None) {
            return request;
        }
        match (&self.mode, self.approach.goal, self.approach.grow_to) {
            (Mode::Returning { rate, .. }, ..) => RateRequest::Track(*rate),
            (Mode::Approach, ..) if self.approach.overshoot.is_some() => RateRequest::Hold,
            (Mode::Approach, Some(goal), _) => RateRequest::Track(goal.rate),
            (Mode::Approach, None, Some(limit)) if ctx.rate < limit => {
                match self.grow(ctx, APPROACH_PACE, self.delay(ctx)) {
                    RateRequest::Track(rate) => RateRequest::Track(rate.min(limit)),
                    other => other,
                }
            }
            _ => RateRequest::Hold,
        }
    }

    fn start_test(&mut self, ctx: &EvalContext) -> RateRequest {
        self.mode = Mode::Testing(StepTest::new(
            ctx.rate,
            self.rises_with_rate(),
            ctx.now,
            // The test looks at the metric before smoothing.
            ctx.delay.max(self.approach.delay),
            self.source.spacing(self.interval),
            self.test_limit,
        ));
        RateRequest::Hold
    }

    /// The rate went past the target: cut it, and learn from the time until the
    /// metric falls which rate would have been right.
    fn recover(&mut self, ctx: &EvalContext, raw: f64) -> RateRequest {
        let assumed = self.delay(ctx);
        let Some(overshoot) = &mut self.approach.overshoot else {
            return RateRequest::Hold;
        };
        let recent = overshoot.recent.smooth(raw);
        overshoot.peak = overshoot.peak.max(recent);
        overshoot.unanswered |= self.last_value.is_infinite();
        if overshoot.cut_at.is_none() && recent < 1.0 {
            // It ended without a cut for it, as an outage does that made another
            // constraint cut the rate.
            self.approach.overshoot = None;
            self.approach.crossed = None;
            self.smoother.reset();
            self.smoother.smooth(raw);
            return RateRequest::Hold;
        }
        if let Some(cut_at) = overshoot.cut_at {
            if recent < overshoot.peak * FALLEN {
                // How long a target is down is not the delay of the metric.
                let delay = ctx.now.duration_since(cut_at);
                let measured = !overshoot.unanswered;
                let delay = if measured { delay } else { assumed };
                if measured {
                    self.approach.delay = delay.mul_f64(SETTLING);
                } else {
                    // It would take a while to come down from there.
                    self.smoother.reset();
                    self.smoother.smooth(raw);
                }
                let crossing_rate = self
                    .approach
                    .crossed
                    .and_then(|t| ctx.history.rate_before(t, delay));
                // After an outage from the start on, nothing is known yet.
                self.approach.goal = match (crossing_rate, measured) {
                    (None, false) => None,
                    (rate, _) => Some(Goal {
                        rate: rate.unwrap_or(ctx.rate) * BELOW_CROSSING,
                        up: false,
                        last: !measured,
                        until: ctx.now + GOAL_PATIENCE.max(delay * 3),
                    }),
                };
                self.approach.overshoot = None;
                self.approach.overshoots += 1;
                if measured {
                    self.approach.too_high = crossing_rate;
                }
                if self.approach.overshoots >= MAX_OVERSHOOTS {
                    let rate = crossing_rate.unwrap_or(ctx.rate) * BELOW_CROSSING;
                    self.give_up_steep(ctx, rate);
                    return RateRequest::Hold;
                }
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
        // At the lowest rate the arbiter cannot cut. The failures so far must not
        // count any longer than after a cut.
        self.source.rate_was_cut();
        let (strongest, gentlest) = OVERSHOOT_CUT;
        RateRequest::Cut((1.0 / raw).clamp(strongest, gentlest))
    }

    /// Too many requests got no answer in earlier windows, and it is not known yet
    /// whether that goes on. The control law has already reacted to these windows.
    /// Doing so again would integrate one event for as long as it takes to be sure
    /// that it is over, which is the longer the lower the rate. But the error is not
    /// positive either, so the rate must not grow.
    fn wait_for_news(&mut self, ctx: &EvalContext) -> Evaluation {
        // The next error does not apply to this time.
        if let Some(last) = &mut self.last_error {
            last.waited += ctx.dt;
        }
        Evaluation::hold_without_data(self.last_severity)
    }

    fn pid(&mut self, ctx: &EvalContext, ratio: f64) -> RateRequest {
        // Set by configuration, or whenever tuning ends.
        let Some(gains) = self.gains else {
            return RateRequest::Hold;
        };
        let error = self.error(ratio);
        // The metric need not have a value in every window.
        let longest_gap = MAX_GAP.max(self.source.spacing(self.interval));
        let (slope, dt) = match &self.last_error {
            Some(last) if last.at < ctx.now => {
                let gap = ctx.now.duration_since(last.at);
                let measured = gap.as_secs_f64() - last.waited;
                (
                    (error - last.error) / gap.as_secs_f64(),
                    measured.min(longest_gap.as_secs_f64()).max(ctx.dt),
                )
            }
            _ => (0.0, ctx.dt),
        };
        self.last_error = Some(LastError {
            at: ctx.now,
            error,
            waited: 0.0,
        });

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
        self.source.lag(&self.smoother, self.interval)
    }

    fn evaluate(&mut self, ctx: &EvalContext) -> Evaluation {
        self.proposal = None;
        self.now = ctx.now;
        let mut reading = self.source.read(ctx, None);
        // The tuning has a way of its own to handle outages.
        let is_tuned = matches!(self.mode, Mode::Tuned);
        let unknown = self.source.unknown().filter(|_| is_tuned);
        match unknown {
            Some(Unknown::Before(Some(value))) => reading = Reading::Value(value),
            Some(Unknown::Before(None) | Unknown::Recently) => return self.wait_for_news(ctx),
            Some(Unknown::Now) | None => {}
        }
        let raw = match reading {
            Reading::Value(value) => {
                self.last_value = value;
                // Bound the value to where the error saturates anyway.
                let most = match self.gains {
                    Some(_) => 1.0 - MIN_ERROR,
                    None => MAX_OVERSHOOT,
                };
                (value / self.target).clamp(0.0, most)
            }
            Reading::Gap => {
                return Evaluation {
                    request: self.bridge_gap(ctx),
                    ..Evaluation::hold_without_data(self.last_severity)
                };
            }
            Reading::Lost(behavior) => {
                self.smoother.reset();
                self.reset_history();
                self.abort_test();
                self.attainment.interrupt();
                let retreat = self.source.retreat(self.target);
                return super::lost_signal(behavior, ctx.rate, retreat, LOST_SIGNAL_CUT);
            }
        };
        self.smoother
            .set_interval(self.source.spacing(self.interval));
        let smoothed = match unknown {
            // So many requests without an answer are not noise.
            Some(Unknown::Now) => self.smoother.smooth_certain(raw),
            _ => self.smoother.smooth(raw),
        };
        self.attainment.observe(self.error(smoothed), ctx.dt);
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

    fn disregard(&mut self) {
        self.smoother.reset();
        self.reset_history();
        self.abort_test();
    }

    fn settle(&mut self, before: f64, applied: f64) {
        if (applied / before - 1.0).abs() > 0.001 {
            self.approach.moved = Some(self.now);
        }
        if let Some(overshoot) = &mut self.approach.overshoot {
            // The arbiter may have reasons not to cut, or cut on its own.
            if applied < 0.95 * before {
                self.source.rate_was_cut();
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

    fn decided(&mut self, rate: f64, by: Option<&str>, bound: Option<Bound>, dt: Duration) {
        self.source.check_direction(bound, dt, self.target);
        self.bound = bound;
        self.applied = Some(rate);
        self.attainment.decided_by(by, dt.as_secs_f64());
    }

    fn on_pause(&mut self) {
        self.source.pause();
        self.attainment.interrupt();
        self.applied = None;
    }

    fn on_resume(&mut self, now: Instant) {
        self.source.restart(now);
        self.disregard();
    }

    fn observe_warmup(&mut self, ctx: &EvalContext) {
        self.source.watch(ctx);
    }

    fn warnings(&self) -> Vec<String> {
        let mut warnings = self.source.warnings();
        // One about the signal explains it already.
        if !self.source.explains_a_miss() {
            warnings.extend(self.not_there());
        }
        warnings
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
            state.push(("ki_per_s".into(), gains.ki));
            state.push(("kd_s".into(), gains.kd));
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
                if let Some(measured) = &self.measured {
                    let ease = self.ease(measured.target);
                    let follow = |gain: f64, cautious: f64| (gain * ease).max(gain.min(cautious));
                    self.gains = Some(Gains {
                        kp: follow(measured.gains.kp, measured.cautious.kp),
                        ki: follow(measured.gains.ki, measured.cautious.ki),
                        kd: 0.0,
                    });
                }
                self.attainment = Attainment::default();
                // The smoother holds values relative to the old target.
                self.smoother.reset();
                self.reset_history();
                self.abort_test();
                // The delay is still the same.
                self.approach = Approach {
                    delay: self.approach.delay,
                    ..Approach::default()
                };
                Ok(json!({
                    "ok": true,
                    "previous_target": previous,
                    "new_target": target,
                }))
            }
            "set_gains" => {
                if ["ki", "kd"].iter().any(|name| params.get(name).is_some()) {
                    return Err(OLD_GAINS.into());
                }
                let kp = super::non_negative_number(params, "kp")?;
                let ki = super::positive_number(params, "ki_per_s")?;
                let kd = super::non_negative_number(params, "kd_s")?;
                self.gains = Some(Gains { kp, ki, kd });
                self.measured = None;
                self.mode = Mode::Tuned;
                self.reset_history();
                Ok(json!({
                    "ok": true,
                    "new_gains": { "kp": kp, "ki_per_s": ki, "kd_s": kd },
                }))
            }
            other => Err(format!(
                "unknown action '{other}' for a setpoint constraint; \
                 available: set_target, set_gains"
            )),
        }
    }
}

// SCRATCH for the assessment of the rate control. Not for main.
#[cfg(test)]
mod scratch_tests {
    use netanvil_types::{ExternalMetricRef, MetricRef, MetricsSummary, SmootherConfig};

    use super::super::history::RateHistory;
    use super::*;

    const DT: Duration = Duration::from_secs(3);

    struct Bench {
        constraint: SetpointConstraint,
        history: RateHistory,
        now: Instant,
        rate: f64,
    }

    impl Bench {
        /// A setpoint of 100 on a signal that rises with the rate, with gains to
        /// be found by autotuning.
        fn new() -> Self {
            let now = Instant::now();
            let config = SetpointConstraintConfig {
                id: "load".into(),
                metric: MetricRef::External(ExternalMetricRef::new(
                    "load",
                    SignalDirection::HigherIsWorse,
                )),
                smoother: None,
                target: 100.0,
                gains: GainsConfig::Auto {
                    autotune_duration: GainsConfig::DEFAULT_AUTOTUNE_DURATION,
                    smoothing: 1.0,
                },
            };
            let smoother = Smoother::new(&SmootherConfig::None, DT);
            Self {
                constraint: SetpointConstraint::new(&config, smoother, DT, now),
                history: RateHistory::default(),
                now,
                rate: 100.0,
            }
        }

        /// One window with this value of the signal. The arbiter applies what the
        /// constraint asks for.
        fn window(&mut self, value: f64) -> Evaluation {
            self.now += DT;
            self.history.record(self.now, self.rate);
            let summary = MetricsSummary {
                total_requests: (self.rate * 3.0) as u64,
                window_duration: DT,
                external_signals: vec![("load".into(), value)],
                ..Default::default()
            };
            let evaluation = self.constraint.evaluate(&EvalContext {
                summary: &summary,
                now: self.now,
                dt: 3.0,
                rate: self.rate,
                history: &self.history,
                delay: DT,
                last_increase: None,
            });
            let applied = match evaluation.request {
                RateRequest::Cut(factor) => self.rate * factor,
                RateRequest::Track(rate) => rate,
                _ => self.rate,
            };
            self.constraint.settle(self.rate, applied);
            self.constraint.decided(applied, Some("load"), None, DT);
            self.rate = applied;
            evaluation
        }
    }

    /// The command `set_gains` makes the constraint `Tuned` whatever it was doing.
    /// If it was recovering from an overshoot of the autotuning, the overshoot is
    /// never ended: the constraint reports a violation in every window from then
    /// on, with the metric at half the target.
    #[test]
    fn set_gains_during_an_overshoot_leaves_a_violation_that_never_ends() {
        let mut bench = Bench::new();
        // On the way up, the signal is far below the target.
        for _ in 0..3 {
            let evaluation = bench.window(40.0);
            assert!(!evaluation.violated);
        }
        // Then it is at twice the target: an overshoot, which is cut.
        let evaluation = bench.window(200.0);
        assert!(matches!(evaluation.request, RateRequest::Cut(_)));
        assert!(evaluation.violated);
        assert!(matches!(bench.constraint.mode, Mode::Approach));
        assert!(bench.constraint.approach.overshoot.is_some());

        let gains = json!({ "kp": 0.05, "ki_per_s": 0.005, "kd_s": 0.0 });
        bench.constraint.apply_update("set_gains", &gains).unwrap();

        // The state that no transition was written for.
        assert!(matches!(bench.constraint.mode, Mode::Tuned));
        assert!(bench.constraint.approach.overshoot.is_some());
        // Ten minutes at half the target, and it still counts as violated.
        for _ in 0..200 {
            let evaluation = bench.window(50.0);
            assert!(matches!(evaluation.request, RateRequest::Track(_)));
            assert!(evaluation.severity < 0.6);
            assert!(evaluation.violated, "the overshoot has ended");
        }
        // Only what aborts a test ends it: a hold and release, a lost signal, a
        // command of the arbiter, or a new target.
        bench.constraint.on_resume(bench.now);
        assert!(!bench.window(50.0).violated);
    }

    /// The same command one window after the overshoot has ended is harmless.
    #[test]
    fn set_gains_after_the_overshoot_is_fine() {
        let mut bench = Bench::new();
        for _ in 0..3 {
            bench.window(40.0);
        }
        assert!(bench.window(200.0).violated);
        // The cut works: the signal falls, and the overshoot ends.
        let mut windows = 0;
        while bench.constraint.approach.overshoot.is_some() {
            bench.window(50.0);
            windows += 1;
            assert!(windows < 20);
        }
        let gains = json!({ "kp": 0.05, "ki_per_s": 0.005, "kd_s": 0.0 });
        bench.constraint.apply_update("set_gains", &gains).unwrap();
        for _ in 0..20 {
            assert!(!bench.window(50.0).violated);
        }
    }
}
