//! The adaptive rate controller.
//!
//! See the [module documentation](super) for how it is put together.

use std::sync::Arc;
use std::time::{Duration, Instant};

use netanvil_types::{
    BoundsConfig, ControllerInfo, ControllerMetric, ControllerType, CooldownPolicyConfig,
    MetricsSummary, RateChangeLimitsConfig, RateController, RateDecision, WarmupConfig,
    POLICY_TICK,
};
use serde_json::json;

use super::builder::ControlTiming;
use super::ceiling::ProgressiveCeiling;
use super::clock::Clock;
use super::constraint::{Constraint, ConstraintClass, EvalContext, Evaluation, RateRequest};
use super::floor::KnownGoodRate;
use super::growth::{growth_ticks, Growth};
use super::history::RateHistory;
use super::policy_ticks;
use super::shortfall::Shortfall;
use super::threshold::EXTREME_SEVERITY;
use super::trace::{ArbiterRecord, EvaluationRecord, Participation, TickRecord, TraceRecorder};
use super::wrong_way::Bound;

/// Binding label while the target does not complete any requests.
const NO_COMPLETIONS: &str = "no-completions";
/// How long a target may go without completing anything before the rate is cut.
pub const STALL_PATIENCE: Duration = POLICY_TICK.saturating_mul(3);
/// Cut applied to a stalled target, once per feedback delay.
const STALL_CUT: f64 = 0.5;
/// Requests expected in a window from which "none completed" is suspicious when
/// the number of outstanding requests is not known.
const STALL_MIN_EXPECTED: f64 = 5.0;
/// Upper bound on what latency contributes to the assumed feedback delay.
const MAX_LATENCY_DELAY: Duration = Duration::from_secs(60);
/// Upper bound on a cooldown derived from earlier recoveries.
const MAX_LEARNED_COOLDOWN: Duration = POLICY_TICK.saturating_mul(20);
/// Weight of the latest recovery time in its moving average.
const RECOVERY_ALPHA: f64 = 0.3;
/// A violation that shrank to this part of what it was at the last cut is
/// recovering, so it does not need another cut yet.
const RECOVERING: f64 = 0.8;
/// A violation that grew by this factor since the last cut is not waited out...
const ESCALATING: f64 = 2.0;
/// ... if it is not just one bad window.
const ESCALATING_WINDOWS: u32 = 2;
/// Part of the requests of a window that must have completed for the rate to grow.
const MIN_COMPLETED: f64 = 0.5;
/// By which factor an earlier rate has to exceed the present one for its metrics
/// to say nothing about it.
const CLEARLY_HIGHER: f64 = 1.05;

pub struct ArbiterConfig {
    pub constraints: Vec<Box<dyn Constraint>>,
    pub initial_rps: f64,
    pub bounds: BoundsConfig,
    pub warmup: Option<WarmupConfig>,
    pub growth: Growth,
    pub cooldown: CooldownPolicyConfig,
    pub known_good: KnownGoodRate,
    pub limits: RateChangeLimitsConfig,
    pub timing: ControlTiming,
    pub clock: Arc<dyn Clock>,
    pub trace: TraceRecorder,
}

/// The last backoff. Its effect shows up in the metrics only after the feedback
/// delay; until then, cutting again would be a reaction to old news.
struct Backoff {
    /// When each constraint started to wait for the effect: when the rate
    /// reached the intended value, or when its violation was last found to be
    /// shrinking. The last entry is for missing completions.
    waiting_since: Vec<Instant>,
    /// When that ends, if it does not depend on the latency any more.
    waiting_until: Vec<Option<Instant>>,
    /// Highest momentary severity of each constraint while it waited. Smoothing can
    /// still rise when the trouble is already getting less.
    ///
    /// This is kept when the violation ends. So a later, less severe one looks as if a
    /// cut was already working, and its first cut has to wait. That can take several
    /// feedback delays, up to about a minute, if a setpoint lowers the rate a bit
    /// meanwhile and the violation gets less severe with it. To forget the value at the
    /// end costs more with a target that hangs for some seconds again and again: it then
    /// gets more cuts, although waiting would be enough, and after each one it takes a
    /// setpoint minutes to reach the old rate.
    peak: Vec<f64>,
    /// How bad it was at the cut, by the worst metric. One event shows in several
    /// of them, and not in all at the same time. After a command, that is not
    /// known until the next window ends.
    level: Option<f64>,
    /// Each constraint: for how many windows it has been much worse than that.
    worse: Vec<u32>,
    /// This cut did not wait for the effect of the one before. The same news
    /// must not lead to a third.
    escalated: bool,
    /// The known-good floor reduced this cut.
    floored: bool,
    /// Somebody lowered the rate; no constraint asked for it.
    commanded: bool,
}

impl Backoff {
    fn is_waiting(&self, slot: usize, delay: Duration, now: Instant) -> bool {
        match self.waiting_until[slot] {
            Some(end) => now < end,
            None => now.duration_since(self.waiting_since[slot]) < delay,
        }
    }

    fn wait_again(&mut self, slot: usize, now: Instant) {
        self.waiting_since[slot] = now;
        self.waiting_until[slot] = None;
    }
}

/// A cut that rate-of-change limits spread over several ticks.
struct Descent {
    target: f64,
    binding: usize,
}

/// Rate controller that composes constraints and applies rate-wide policies.
pub struct Arbiter {
    constraints: Vec<Box<dyn Constraint>>,
    rate: f64,
    bounds: BoundsConfig,

    warmup: Option<(f64, Instant)>,
    ceiling: ProgressiveCeiling,
    growth: Growth,
    cooldown: CooldownPolicyConfig,
    known_good: KnownGoodRate,
    limits: RateChangeLimitsConfig,
    timing: ControlTiming,

    last_tick: Instant,
    last_increase: Option<Instant>,
    history: RateHistory,
    shortfall: Shortfall,
    /// The rate that is applied instead of `rate` during a hold.
    held: Option<f64>,
    /// Latest measured p99, as an estimate of how long requests take.
    latency: Duration,
    cooldown_until: Instant,
    backoff: Option<Backoff>,
    descent: Option<Descent>,
    /// Severity of each constraint at the last cut; the last entry is for
    /// missing completions.
    cut_severity: Vec<f64>,
    /// Start of the current run of violations, from its first cut.
    episode: Option<Instant>,
    /// Average time from the first cut to the end of an episode, in seconds.
    recovery: Option<f64>,
    stalled_since: Option<Instant>,
    /// At least one request has completed.
    answered: bool,
    /// The rate that caused the violation that is going on.
    culprit: Option<f64>,

    binding: Option<usize>,
    backoff_count: u32,
    ticks: u32,
    clock: Arc<dyn Clock>,
    trace: TraceRecorder,
}

impl Arbiter {
    /// The configuration must have passed `RateConfig::validate`.
    pub(super) fn new(config: ArbiterConfig) -> Self {
        let now = config.clock.now();
        let bounds = BoundsConfig {
            min_rps: config.bounds.lowest_rate(),
            max_rps: config.bounds.max_rps,
        };
        let warmup_rps = config.warmup.as_ref().map(|w| w.rps);
        let rate = warmup_rps
            .unwrap_or(config.initial_rps)
            .clamp(bounds.min_rps, bounds.max_rps);
        let mut ceiling = ProgressiveCeiling::new(
            config.initial_rps.max(rate),
            bounds.max_rps,
            config.timing.test_duration / 2,
            config.clock.clone(),
        );
        if warmup_rps.is_none() {
            ceiling.start_now();
        }
        Self {
            cut_severity: vec![0.0; config.constraints.len() + 1],
            constraints: config.constraints,
            rate,
            bounds,
            warmup: config.warmup.map(|w| (w.rps, now + w.duration)),
            ceiling,
            growth: config.growth,
            cooldown: config.cooldown,
            known_good: config.known_good,
            limits: config.limits,
            timing: config.timing,
            last_tick: now,
            last_increase: None,
            history: RateHistory::default(),
            shortfall: Shortfall::default(),
            held: None,
            latency: Duration::ZERO,
            cooldown_until: now,
            backoff: None,
            descent: None,
            episode: None,
            recovery: None,
            stalled_since: None,
            answered: false,
            culprit: None,
            binding: None,
            backoff_count: 0,
            ticks: 0,
            clock: config.clock,
            trace: config.trace,
        }
    }

    /// Slot in `cut_severity` and `binding` that stands for a stalled target.
    fn stall_slot(&self) -> usize {
        self.constraints.len()
    }

    fn label(&self, slot: usize) -> &str {
        self.constraints
            .get(slot)
            .map_or(NO_COMPLETIONS, |c| c.id())
    }

    /// Time until metrics show the effect of a rate change, without smoothing.
    fn delay(&self) -> Duration {
        self.cooldown.feedback_delay.unwrap_or(
            self.timing.control_interval
                + self.timing.metrics_delay
                + self.latency.min(MAX_LATENCY_DELAY),
        )
    }

    /// Same, for what the constraint in `slot` sees after its smoothing.
    fn delay_for(&self, slot: usize) -> Duration {
        match (self.cooldown.feedback_delay, self.constraints.get(slot)) {
            (Some(delay), _) => delay,
            (None, Some(c)) => self.delay() + c.signal_lag(),
            (None, None) => self.delay(),
        }
    }

    /// Requests are outstanding and none completes. The metrics then have no
    /// samples, which must not pass for a healthy target.
    fn is_stalled(&self, summary: &MetricsSummary) -> bool {
        let expected = self.rate * summary.window_duration.as_secs_f64();
        summary.total_requests == 0
            && match summary.in_flight {
                Some(n) => n > 0,
                None => expected >= STALL_MIN_EXPECTED,
            }
    }

    /// How long requests may go unanswered before the target counts as stalled.
    fn stall_patience(&self) -> Duration {
        let patience = STALL_PATIENCE.max(self.delay() * 2);
        if self.answered {
            return patience;
        }
        // Nothing is known about the latency yet. A slow but healthy target
        // answers at the latest when the requests would time out.
        let timing = &self.timing;
        patience.max(timing.request_timeout + timing.control_interval + timing.metrics_delay)
    }

    /// Whether a cut requested by `slot` should happen now.
    fn may_cut(&mut self, slot: usize, severity: f64, momentary: f64, now: Instant) -> bool {
        let delay = self.delay_for(slot);
        let at_last_cut = self.cut_severity[slot];
        let Some(backoff) = &mut self.backoff else {
            return true;
        };
        if backoff.is_waiting(slot, delay, now) {
            // Old news: it may still get worse before the cut shows.
            backoff.peak[slot] = backoff.peak[slot].max(momentary);
            return !backoff.escalated
                && severity >= EXTREME_SEVERITY
                && backoff.worse[slot] >= ESCALATING_WINDOWS;
        }
        if momentary < 1.0 {
            // Only the smoothing still remembers it.
            return false;
        }
        let shrinking = severity <= RECOVERING * at_last_cut
            || (severity >= EXTREME_SEVERITY && momentary < RECOVERING * backoff.peak[slot]);
        if shrinking && momentary.is_finite() {
            // The cut works. Give it another delay, and judge the next step
            // from here.
            backoff.wait_again(slot, now);
            backoff.peak[slot] = momentary;
            self.cut_severity[slot] = severity;
            return false;
        }
        true
    }

    /// Whether the metrics may still show the rate before it was lowered by a
    /// command.
    fn awaits_command(&self, slot: usize, now: Instant) -> bool {
        self.backoff
            .as_ref()
            .is_some_and(|b| b.commanded && b.is_waiting(slot, self.delay_for(slot), now))
    }

    /// Wait for the effect of a command that has lowered the rate, as after a
    /// cut. Otherwise the new rate gets a cut for what the old one has caused.
    ///
    /// The wait starts when a clearly higher rate was last applied. So commands
    /// that hardly change the rate do not put off a cut again and again.
    fn wait_for_command(&mut self, now: Instant) {
        let Some(since) = self.history.last_above(self.rate * CLEARLY_HIGHER) else {
            return;
        };
        let slots = self.constraints.len() + 1;
        if (0..slots).all(|slot| now.duration_since(since) >= self.delay_for(slot)) {
            return;
        }
        let mut waiting_since = vec![since; slots];
        if let Some(backoff) = &self.backoff {
            if backoff.waiting_since.iter().all(|at| *at >= since) {
                return;
            }
            for (at, old) in waiting_since.iter_mut().zip(&backoff.waiting_since) {
                *at = since.max(*old);
            }
        }
        self.backoff = Some(Backoff {
            waiting_since,
            waiting_until: vec![None; slots],
            peak: vec![0.0; slots],
            level: None,
            worse: vec![0; slots],
            escalated: false,
            floored: false,
            commanded: true,
        });
    }

    /// Decide with the first window that ends after a command what may end the
    /// wait for it.
    ///
    /// If a limit was violated already, the requests from before can get slower
    /// for as long as the target works on their queue. So the wait follows the
    /// latency, and it does not matter how bad it gets, unless requests pile up
    /// at the new rate as well. If all was well, there is
    /// no such queue: what gets bad now is news, and must neither prolong the
    /// wait nor be ignored. In both cases, a wait that is over stays over.
    fn see_command(&mut self, momentary: &[f64], now: Instant) {
        let delays: Vec<_> = (0..momentary.len()).map(|i| self.delay_for(i)).collect();
        let Some(backoff) = self.backoff.as_mut().filter(|b| b.commanded) else {
            return;
        };
        let is_first = backoff.level.is_none();
        if is_first {
            let worst = momentary.iter().copied().fold(0.0, f64::max);
            backoff.level = Some(worst.max(1.0));
            backoff.escalated = worst >= 1.0;
        }
        for (slot, delay) in delays.into_iter().enumerate() {
            if backoff.waiting_until[slot].is_some() {
                continue;
            }
            if is_first && !backoff.escalated {
                backoff.waiting_until[slot] = Some(backoff.waiting_since[slot] + delay);
            } else if !backoff.is_waiting(slot, delay, now) {
                backoff.waiting_until[slot] = Some(now);
            }
        }
    }

    /// Requests pile up at the new rate. So it is not only the old ones that are
    /// slow, and the metrics can be judged.
    fn stop_waiting_for_command(&mut self, now: Instant) {
        let Some(backoff) = self.backoff.as_mut().filter(|b| b.commanded) else {
            return;
        };
        for end in &mut backoff.waiting_until {
            *end = Some(end.map_or(now, |end| end.min(now)));
        }
    }

    /// Where a cut by `slot` leads, after the known-good floor.
    fn cut_target(&mut self, slot: usize, factor: f64, severity: f64) -> (f64, bool) {
        let target = self.rate * factor;
        let catastrophic = severity >= EXTREME_SEVERITY
            || self
                .constraints
                .get(slot)
                .map_or(true, |c| c.class() == ConstraintClass::Catastrophic);
        match self.known_good.floor() {
            Some(floor) if !catastrophic && target < floor => {
                let was_floored = self.backoff.as_ref().is_some_and(|b| b.floored);
                if was_floored && self.rate <= floor * 1.001 {
                    // Already waited at the floor, and the violation persists.
                    tracing::info!(floor, "known-good floor no longer holds, discarding it");
                    self.known_good.discard();
                    (target, false)
                } else {
                    // The floor limits the cut; it does not raise the rate.
                    (floor.min(self.rate), true)
                }
            }
            _ => (target, false),
        }
    }

    /// Bookkeeping for a new backoff.
    fn start_backoff(
        &mut self,
        slot: usize,
        floored: bool,
        severities: &[f64],
        momentary: &[f64],
        now: Instant,
    ) {
        self.cut_severity.copy_from_slice(severities);
        let delay = self.delay_for(slot);
        let escalated = self
            .backoff
            .as_ref()
            .is_some_and(|b| b.is_waiting(slot, delay, now));
        // What the cut was made for. If smoothing still hid how bad it is, the
        // cut was too gentle, and another one has to be possible.
        let worst = severities.iter().copied().fold(0.0, f64::max);
        let level = match worst >= EXTREME_SEVERITY {
            true => momentary.iter().copied().fold(worst, f64::max),
            false => worst,
        };
        self.backoff = Some(Backoff {
            waiting_since: vec![now; severities.len()],
            waiting_until: vec![None; severities.len()],
            peak: momentary.to_vec(),
            level: Some(level),
            worse: vec![0; severities.len()],
            escalated,
            floored,
            commanded: false,
        });
        self.backoff_count += 1;
        if self.episode.is_none() {
            self.episode = Some(now);
            self.growth
                .record_failure(self.culprit.unwrap_or(self.rate));
        }

        let learned = self.recovery.map_or(Duration::ZERO, |secs| {
            Duration::from_secs_f64(
                (secs * self.cooldown.recovery_multiplier).min(MAX_LEARNED_COOLDOWN.as_secs_f64()),
            )
        });
        let cooldown = (POLICY_TICK * self.cooldown.min_ticks)
            .max(learned)
            .max(self.delay_for(slot));
        self.cooldown_until = self.cooldown_until.max(now + cooldown);
        tracing::info!(
            constraint = self.label(slot),
            severity = severities[slot],
            rate = self.rate,
            floored,
            cooldown_secs = cooldown.as_secs_f64(),
            "backing off"
        );
    }

    fn finish_warmup(&mut self) {
        tracing::info!(rate = self.rate, "warmup complete, starting active control");
        self.warmup = None;
        self.ceiling.start_now();
    }

    fn tick(&mut self, summary: &MetricsSummary) {
        let now = self.clock.now();
        // A coordinator that was stalled must not cause a jump.
        let dt = now
            .duration_since(self.last_tick)
            .min(self.timing.control_interval * 2)
            .as_secs_f64();
        self.last_tick = now;
        self.ticks += 1;
        if self.warmup.is_some_and(|(_, end)| now >= end) {
            self.finish_warmup();
        }
        self.history.record(now, self.rate);
        let latency = self.timing.metrics_delay + self.latency.min(MAX_LATENCY_DELAY);
        self.shortfall.observe(summary, &self.history, latency, now);
        if self.shortfall.is_certain() {
            self.stop_waiting_for_command(now);
        }
        if let Some(ns) = summary.latency_p99_ns {
            self.latency = Duration::from_nanos(ns);
        }
        self.answered |= summary.total_requests > 0;

        // ── Evaluate ──
        let ctx = EvalContext {
            summary,
            now,
            dt,
            rate: self.rate,
            history: &self.history,
            delay: self.delay(),
            last_increase: self.last_increase,
        };
        let warming_up = self.warmup.is_some();
        let evaluations: Vec<Option<Evaluation>> = self
            .constraints
            .iter_mut()
            .map(|c| {
                if warming_up && c.class() != ConstraintClass::Catastrophic {
                    c.observe_warmup(&ctx);
                    None
                } else {
                    Some(c.evaluate(&ctx)).filter(|e| e.request != RateRequest::Absent)
                }
            })
            .collect();

        for slot in 0..self.constraints.len() {
            if self.awaits_command(slot, now) {
                self.constraints[slot].disregard();
            }
        }

        let stalled = self.is_stalled(summary);
        if !stalled {
            self.stalled_since = None;
        }
        let stall_slot = self.stall_slot();
        let mut severities: Vec<f64> = evaluations
            .iter()
            .map(|e| e.map_or(0.0, |e| e.severity))
            .collect();
        severities.push(if stalled { EXTREME_SEVERITY } else { 0.0 });
        let mut momentary: Vec<f64> = evaluations
            .iter()
            .map(|e| e.map_or(0.0, |e| e.momentary))
            .collect();
        momentary.push(severities[stall_slot]);

        let level = self.backoff.as_ref().and_then(|b| b.level);
        self.see_command(&momentary, now);
        if let (Some(backoff), Some(level)) = (&mut self.backoff, level) {
            for (worse, momentary) in backoff.worse.iter_mut().zip(&momentary) {
                // Severities have no upper bound here: after a bad start it can
                // still get much worse. What is infinitely bad counts as worse
                // than itself, since nothing shows whether it did get worse: a
                // target that does not answer after the first cut gets a second.
                let is_worse = *momentary >= ESCALATING * level && *momentary > 1.0;
                *worse = if is_worse { *worse + 1 } else { 0 };
            }
        }

        let violated = stalled || evaluations.iter().flatten().any(|e| e.violated);
        if !violated {
            self.culprit = None;
        } else if self.culprit.is_none() {
            let worst = (0..severities.len())
                .max_by(|a, b| severities[*a].total_cmp(&severities[*b]))
                .unwrap_or(stall_slot);
            self.culprit = self.history.rate_before(now, self.delay_for(worst));
        }
        let healthy = !stalled
            && summary.total_requests > 0
            && evaluations.iter().any(Option::is_some)
            && evaluations.iter().flatten().all(|e| e.healthy);
        if summary.total_requests > 0 && !violated {
            if let Some(start) = self.episode.take() {
                let secs = now.duration_since(start).as_secs_f64();
                self.recovery = Some(self.recovery.map_or(secs, |old| {
                    RECOVERY_ALPHA * secs + (1.0 - RECOVERY_ALPHA) * old
                }));
                self.cut_severity.fill(0.0);
            }
        }
        let slowest = (0..self.constraints.len())
            .map(|slot| self.delay_for(slot))
            .max()
            .unwrap_or_default();
        if let Some(rate) = self.known_good.observe(now, self.rate, healthy, slowest) {
            self.growth.record_healthy(rate);
        }

        // ── Growth ──
        // Requires evidence that the target answers, and data for at least one
        // constraint if there are any. A few answers out of many that were due
        // prove nothing, also if it was the client that did not get on, or if the
        // others gave up in its queue for connections.
        let informed =
            self.constraints.is_empty() || warming_up || evaluations.iter().any(Option::is_some);
        let ceiling = match self.warmup {
            Some((rps, _)) => rps,
            None => self.ceiling.ceiling(),
        };
        if let Some(milestone) = self.ceiling.check_milestone() {
            tracing::info!(progress_pct = milestone, ceiling, "rate ceiling milestone");
        }
        let due = self.rate * summary.window_duration.as_secs_f64();
        let answers = summary.requests_without_client_errors() as f64;
        let answering = answers > 0.0 && answers >= MIN_COMPLETED * due;
        let grown = if answering && informed && now >= self.cooldown_until {
            let limit = self.rate * (1.0 + self.limits.max_increase_pct).powf(growth_ticks(dt));
            self.growth
                .grow(self.rate, dt)
                .min(limit)
                // The ceiling limits growth; a rate above it (after a hold) is
                // not pulled down.
                .min(ceiling.max(self.rate))
        } else {
            self.rate
        };

        // ── Compose: the lowest request wins ──
        let mut rate = grown;
        let mut binding = None;
        let mut desired = vec![None; self.constraints.len()];
        let mut cut: Option<(f64, usize, bool)> = None;
        let mut consider_cut = |this: &mut Self, slot: usize, factor: f64| {
            if this.may_cut(slot, severities[slot], momentary[slot], now) {
                let (target, floored) = this.cut_target(slot, factor, severities[slot]);
                if cut.map_or(true, |(lowest, ..)| target < lowest) {
                    cut = Some((target, slot, floored));
                }
                target
            } else {
                this.rate
            }
        };
        for (slot, evaluation) in evaluations.iter().enumerate() {
            let Some(evaluation) = evaluation else {
                continue;
            };
            let wanted = match evaluation.request {
                RateRequest::Absent | RateRequest::Allow => continue,
                RateRequest::Slow(speed) => self.rate * (grown / self.rate).powf(speed),
                RateRequest::Hold => self.rate,
                RateRequest::Cut(factor) => consider_cut(self, slot, factor),
                RateRequest::Track(target) if target >= grown => continue,
                RateRequest::Track(target)
                    if target < self.rate && self.awaits_command(slot, now) =>
                {
                    self.rate
                }
                RateRequest::Track(target) => target,
            };
            desired[slot] = Some(wanted);
            // Among equal requests, name the one that is most violated.
            let more_severe = binding.map_or(true, |b: usize| severities[slot] > severities[b]);
            if wanted < rate || (wanted == rate && more_severe) {
                rate = wanted;
                binding = Some(slot);
            }
        }
        if stalled {
            let since = *self.stalled_since.get_or_insert(now);
            if now.duration_since(since) >= self.stall_patience() {
                rate = rate.min(consider_cut(self, stall_slot, STALL_CUT));
            }
            binding = Some(stall_slot);
        }

        // ── Backoff ──
        let engaged = cut.is_some();
        if let Some((target, slot, floored)) = cut {
            self.start_backoff(slot, floored, &severities, &momentary, now);
            self.descent = Some(Descent {
                target,
                binding: slot,
            });
        }
        if let Some(descent) = &self.descent {
            if descent.target <= rate {
                rate = descent.target;
                binding = Some(descent.binding);
            }
        }
        let composition_rate = rate;

        // ── Limits ──
        let lowest = self.rate * (1.0 - self.limits.max_decrease_pct).powf(policy_ticks(dt));
        let rate = rate
            .max(lowest)
            .clamp(self.bounds.min_rps, self.bounds.max_rps);
        if let Some(descent) = &self.descent {
            if let Some(backoff) = &mut self.backoff {
                (0..=self.constraints.len()).for_each(|slot| backoff.wait_again(slot, now));
            }
            if rate <= descent.target.max(self.bounds.min_rps) * 1.001 {
                self.descent = None;
            }
        }
        let bound = if rate <= self.bounds.min_rps * 1.001 {
            Some(Bound::Lowest)
        } else if rate >= self.bounds.max_rps * 0.999 {
            Some(Bound::Highest)
        } else {
            None
        };
        let by = binding.and_then(|slot| self.constraints.get(slot));
        let by = by.map(|c| c.id().to_string());
        for c in &mut self.constraints {
            c.settle(self.rate, rate);
            if !warming_up {
                c.decided(rate, by.as_deref(), bound, Duration::from_secs_f64(dt));
            }
        }

        tracing::debug!(
            previous = self.rate,
            rate,
            binding = binding.map(|b| self.label(b)),
            ceiling,
            floor = self.known_good.floor(),
            "arbiter tick"
        );
        if self.trace.is_enabled() {
            let record = TickRecord {
                tick: self.ticks,
                metrics: serde_json::to_value(summary).unwrap_or_default(),
                evaluations: self.evaluation_records(&evaluations, &desired, binding),
                abstainer_count: evaluations
                    .iter()
                    .zip(&desired)
                    .filter(|(e, d)| e.is_some() && d.is_none())
                    .count() as u32,
                arbiter: ArbiterRecord {
                    phase: self.phase().into(),
                    composition_rate,
                    binding: binding.map(|b| self.label(b).to_string()),
                    ceiling,
                    floor: self.known_good.floor(),
                    cooldown_remaining_secs: self.cooldown_remaining(now),
                    backoff_engaged: engaged,
                    failure_rate: self.growth.failure_rate(),
                    backoff_count: self.backoff_count,
                },
                previous_rps: self.rate,
                target_rps: rate,
            };
            self.trace.record(&record);
        }

        self.binding = binding;
        if rate > self.rate {
            self.last_increase = Some(now);
        }
        self.rate = rate;
    }

    fn evaluation_records(
        &self,
        evaluations: &[Option<Evaluation>],
        desired: &[Option<f64>],
        binding: Option<usize>,
    ) -> Vec<EvaluationRecord> {
        self.constraints
            .iter()
            .enumerate()
            .map(|(slot, c)| EvaluationRecord {
                id: c.id().to_string(),
                class: c.class(),
                participation: match (&evaluations[slot], desired[slot]) {
                    (None, _) => Participation::Inactive,
                    (Some(e), None) => Participation::Abstained {
                        severity: e.severity,
                    },
                    (Some(e), Some(desired_rate)) => Participation::Active {
                        severity: e.severity,
                        desired_rate,
                        is_binding: binding == Some(slot),
                    },
                },
                state: c.state(),
            })
            .collect()
    }

    fn phase(&self) -> &'static str {
        if self.warmup.is_some() {
            "warmup"
        } else {
            "active"
        }
    }

    /// Apply bounds that somebody has changed, without waiting for the end of a
    /// window. Each window ends within the bounds anyway.
    fn keep_within_bounds(&mut self) {
        let rate = self.rate.clamp(self.bounds.min_rps, self.bounds.max_rps);
        if rate == self.rate {
            return;
        }
        let now = self.clock.now();
        tracing::info!(previous = self.rate, rate, "rate moved into the new bounds");
        self.history.record(now, self.held.unwrap_or(self.rate));
        // The present window says little about either of the rates.
        self.known_good.restart_streak();
        for c in &mut self.constraints {
            c.settle(self.rate, rate);
        }
        let lowered = rate < self.rate;
        self.rate = rate;
        if lowered {
            // A cut that is still under way may lead further down.
            if self.descent.as_ref().is_some_and(|d| d.target >= rate) {
                self.descent = None;
            }
            self.wait_for_command(now);
        } else {
            self.last_increase = Some(now);
        }
    }

    fn cooldown_remaining(&self, now: Instant) -> f64 {
        self.cooldown_until
            .saturating_duration_since(now)
            .as_secs_f64()
    }
}

impl RateController for Arbiter {
    fn finish(&mut self) -> Result<(), String> {
        self.trace.finish()
    }

    fn warnings(&self) -> Vec<String> {
        self.constraints.iter().flat_map(|c| c.warnings()).collect()
    }

    fn update(&mut self, summary: &MetricsSummary) -> RateDecision {
        self.tick(summary);
        RateDecision {
            target_rps: self.rate,
        }
    }

    fn current_rate(&self) -> f64 {
        self.rate
    }

    fn pause(&mut self, rps: f64) {
        let now = self.clock.now();
        let applied = self.held.replace(rps).unwrap_or(self.rate);
        // Not if it is held from the start.
        if self.ticks > 0 || now > self.last_tick {
            self.history.record(now, applied);
        }
        for c in &mut self.constraints {
            c.on_pause();
        }
    }

    fn resume_from(&mut self, rps: f64) {
        let now = self.clock.now();
        self.rate = rps.clamp(self.bounds.min_rps, self.bounds.max_rps);
        if now.duration_since(self.last_tick) > self.timing.control_interval {
            // Nobody has counted the answers for a while.
            self.shortfall = Shortfall::default();
        }
        self.last_tick = now;
        // Whatever was in progress belongs to the time before the hold.
        self.backoff = None;
        self.descent = None;
        self.episode = None;
        self.stalled_since = None;
        self.culprit = None;
        if let Some(held) = self.held.take() {
            // The rate may have been held for less than a window.
            self.history.record(now, held);
            self.wait_for_command(now);
        }
        self.history.start_over(now);
        self.cooldown_until = now;
        self.cut_severity.fill(0.0);
        self.known_good.restart_streak();
        for c in &mut self.constraints {
            c.on_resume(now);
        }
        tracing::info!(rate = self.rate, "resuming control from the held rate");
    }

    fn last_binding(&self) -> Option<&str> {
        self.binding.map(|slot| self.label(slot))
    }

    fn controller_state(&self) -> Vec<ControllerMetric> {
        let remaining = self.cooldown_remaining(self.clock.now());
        let metric = |name, help, value| ControllerMetric { name, help, value };
        let mut state = vec![
            metric(
                "netanvil_arbiter_ceiling_requests_per_second",
                "Highest rate that the controller may choose at the moment.",
                self.ceiling.ceiling(),
            ),
            metric(
                "netanvil_arbiter_in_cooldown",
                "Whether the rate may not rise yet after it was lowered (0 or 1).",
                if remaining > 0.0 { 1.0 } else { 0.0 },
            ),
            metric(
                "netanvil_arbiter_cooldown_remaining_seconds",
                "How long the rate may not rise yet.",
                remaining,
            ),
            metric(
                "netanvil_arbiter_backoffs_total",
                "How often the controller has lowered the rate because of a limit.",
                self.backoff_count as f64,
            ),
        ];
        if let Some(floor) = self.known_good.floor() {
            state.push(metric(
                "netanvil_arbiter_floor_requests_per_second",
                "Rate that has proved good. A single cut does not go below it.",
                floor,
            ));
        }
        if let Some(rate) = self.growth.failure_rate() {
            state.push(metric(
                "netanvil_arbiter_failure_rate_requests_per_second",
                "Rate at which a limit was exceeded last.",
                rate,
            ));
        }
        state
    }

    fn controller_info(&self) -> ControllerInfo {
        let mut actions = vec!["set_max_rps".to_string(), "set_min_rps".to_string()];
        for c in &self.constraints {
            actions.extend(
                c.actions()
                    .iter()
                    .map(|a| format!("constraint.{}.{a}", c.id())),
            );
        }
        let constraints: Vec<_> = self
            .constraints
            .iter()
            .map(|c| {
                let state: serde_json::Map<_, _> = c
                    .state()
                    .into_iter()
                    .map(|(name, value)| (name, json!(value)))
                    .collect();
                json!({ "id": c.id(), "class": c.class(), "state": state })
            })
            .collect();
        let remaining = self.cooldown_remaining(self.clock.now());
        ControllerInfo {
            controller_type: ControllerType::Arbiter,
            current_rps: self.rate,
            editable_actions: actions,
            params: json!({
                "phase": self.phase(),
                "min_rps": self.bounds.min_rps,
                "max_rps": self.bounds.max_rps,
                "constraints": constraints,
                "binding": self.last_binding(),
                "in_cooldown": remaining > 0.0,
                "cooldown_remaining_secs": remaining,
            }),
        }
    }

    fn apply_update(
        &mut self,
        action: &str,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        match action {
            "set_max_rps" => {
                let max = super::positive_number(params, "max_rps")?;
                if max < self.bounds.min_rps {
                    return Err(format!(
                        "max_rps ({max}) must not be below min_rps ({})",
                        self.bounds.min_rps
                    ));
                }
                let previous = std::mem::replace(&mut self.bounds.max_rps, max);
                self.ceiling.set_end_value(max);
                self.keep_within_bounds();
                Ok(json!({
                    "ok": true,
                    "previous_max_rps": previous,
                    "new_max_rps": max,
                }))
            }
            "set_min_rps" => {
                let requested = super::non_negative_number(params, "min_rps")?;
                if requested > self.bounds.max_rps {
                    return Err(format!(
                        "min_rps ({requested}) must not exceed max_rps ({})",
                        self.bounds.max_rps
                    ));
                }
                let previous = self.bounds.min_rps;
                self.bounds.min_rps = BoundsConfig {
                    min_rps: requested,
                    max_rps: self.bounds.max_rps,
                }
                .lowest_rate();
                self.keep_within_bounds();
                Ok(json!({
                    "ok": true,
                    "previous_min_rps": previous,
                    "new_min_rps": self.bounds.min_rps,
                }))
            }
            _ => {
                // The action name has no dots, the constraint id may.
                let (id, constraint_action) = action
                    .strip_prefix("constraint.")
                    .and_then(|rest| rest.rsplit_once('.'))
                    .ok_or_else(|| {
                        format!(
                            "unknown action '{action}'; available: {}",
                            self.controller_info().editable_actions.join(", ")
                        )
                    })?;
                self.constraints
                    .iter_mut()
                    .find(|c| c.id() == id)
                    .ok_or_else(|| format!("no constraint with id '{id}'"))?
                    .apply_update(constraint_action, params)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use netanvil_types::{IncreasePolicyConfig, SmootherConfig};

    use super::super::clock::TestClock;
    use super::super::smoothing::Smoother;
    use super::super::threshold::ThresholdConstraint;
    use super::*;

    const DELAY: Duration = Duration::from_secs(30);

    /// An arbiter with two constraints, whose metrics take 30 s to show the effect of
    /// a cut.
    struct Bench {
        arbiter: Arbiter,
        /// When the first constraint cut the rate.
        cut_at: Instant,
    }

    impl Bench {
        fn new() -> Self {
            let interval = Duration::from_secs(3);
            let clock = Arc::new(TestClock::new());
            let now = clock.now();
            let constraint = |id| -> Box<dyn Constraint> {
                let config = json!({ "id": id, "metric": { "name": id }, "threshold": 100.0 });
                Box::new(ThresholdConstraint::new(
                    &serde_json::from_value(config).unwrap(),
                    ConstraintClass::OperatingPoint,
                    Smoother::new(&SmootherConfig::None, interval),
                    1000.0,
                    interval,
                    now,
                ))
            };
            let arbiter = Arbiter::new(ArbiterConfig {
                constraints: vec![constraint("first"), constraint("second")],
                initial_rps: 1000.0,
                bounds: BoundsConfig {
                    min_rps: 1.0,
                    max_rps: 10_000.0,
                },
                warmup: None,
                growth: Growth::new(IncreasePolicyConfig::default()),
                cooldown: CooldownPolicyConfig {
                    feedback_delay: Some(DELAY),
                    ..Default::default()
                },
                known_good: KnownGoodRate::new(Default::default(), now),
                limits: Default::default(),
                timing: ControlTiming {
                    control_interval: interval,
                    metrics_delay: Duration::ZERO,
                    request_timeout: Duration::from_secs(30),
                    test_duration: Duration::from_secs(600),
                },
                clock,
                trace: TraceRecorder::Noop,
            });
            Self {
                arbiter,
                cut_at: now,
            }
        }

        /// Right after a cut for a violation of the first constraint.
        fn after_cut(severities: [f64; 2], momentary: [f64; 2]) -> Self {
            let mut bench = Self::new();
            let with_stall = |[a, b]: [f64; 2]| [a, b, 0.0];
            let (severities, momentary) = (with_stall(severities), with_stall(momentary));
            let now = bench.cut_at;
            let arbiter = &mut bench.arbiter;
            arbiter.start_backoff(0, false, &severities, &momentary, now);
            bench
        }

        /// The answer for a constraint, some seconds after the cut.
        fn may_cut(&mut self, slot: usize, secs: u64, severity: f64, momentary: f64) -> bool {
            let now = self.cut_at + Duration::from_secs(secs);
            self.arbiter.may_cut(slot, severity, momentary, now)
        }

        fn worse_for(&mut self, windows: u32) {
            self.arbiter.backoff.as_mut().unwrap().worse[0] = windows;
        }
    }

    #[test]
    fn a_cut_waits_for_the_effect_of_the_one_before() {
        assert!(Bench::new().may_cut(0, 0, 1.5, 1.5), "the first");
        let mut bench = Bench::after_cut([1.5, 1.2], [1.5, 1.2]);
        for (slot, severity) in [(0, 1.5), (1, 1.2)] {
            assert!(!bench.may_cut(slot, 29, severity, severity), "{slot}");
            assert!(bench.may_cut(slot, 30, severity, severity), "{slot}");
        }
    }

    #[test]
    fn only_what_gets_extremely_bad_for_long_enough_does_not_wait_and_only_once() {
        let (below, extreme) = (0.95 * EXTREME_SEVERITY, 1.5 * EXTREME_SEVERITY);
        let mut bench = Bench::after_cut([1.5, 0.0], [1.5, 0.0]);
        bench.worse_for(ESCALATING_WINDOWS - 1);
        assert!(
            !bench.may_cut(0, 3, extreme, extreme),
            "maybe just one bad window"
        );
        bench.worse_for(ESCALATING_WINDOWS);
        assert!(!bench.may_cut(0, 6, below, extreme), "not extreme");
        assert!(!bench.may_cut(1, 6, extreme, extreme), "another constraint");
        assert!(bench.may_cut(0, 6, extreme, extreme));

        let now = bench.cut_at + Duration::from_secs(6);
        let severities = [extreme, 0.0, 0.0];
        let arbiter = &mut bench.arbiter;
        arbiter.start_backoff(0, false, &severities, &severities, now);
        bench.worse_for(ESCALATING_WINDOWS);
        assert!(
            !bench.may_cut(0, 12, 2.0 * extreme, 2.0 * extreme),
            "the second time"
        );
        assert!(
            bench.may_cut(0, 36, 2.0 * extreme, 2.0 * extreme),
            "after waiting"
        );
    }

    #[test]
    fn a_violation_that_only_smoothing_remembers_is_neither_cut_nor_waited_for() {
        let mut bench = Bench::after_cut([2.0, 0.0], [2.0, 0.0]);
        assert!(!bench.may_cut(0, 30, 1.9, 0.99));
        assert!(bench.may_cut(0, 33, 1.9, 1.9));
    }

    #[test]
    fn a_violation_that_recedes_gets_more_time_and_is_then_judged_by_what_is_left() {
        let mut bench = Bench::after_cut([2.0, 0.0], [2.0, 0.0]);
        assert!(!bench.may_cut(0, 30, 1.5, 1.5), "less than 0.8 of 2");
        assert!(!bench.may_cut(0, 59, 1.5, 1.5), "waits again");
        assert!(bench.may_cut(0, 60, 1.4, 1.4), "more than 0.8 of 1.5");
    }

    /// Of an extreme violation, the severity may be bounded or lag behind.
    #[test]
    fn an_extreme_violation_recedes_when_a_single_window_shows_it() {
        let cut = || Bench::after_cut([5.0, 0.0], [100.0, 0.0]);
        assert!(cut().may_cut(0, 30, 5.0, 90.0));
        assert!(!cut().may_cut(0, 30, 5.0, 70.0));
        // It is compared with the worst window since the cut.
        let mut bench = cut();
        assert!(!bench.may_cut(0, 10, 5.0, 200.0));
        assert!(!bench.may_cut(0, 30, 5.0, 150.0), "less than 0.8 of 200");
        assert!(!bench.may_cut(0, 59, 5.0, 130.0), "waits again");
        assert!(bench.may_cut(0, 60, 5.0, 130.0), "more than 0.8 of 150");
    }

    #[test]
    fn one_better_window_does_not_mean_that_a_mild_violation_recedes() {
        let mut bench = Bench::after_cut([2.0, 0.0], [10.0, 0.0]);
        assert!(bench.may_cut(0, 30, 2.0, 2.0));
    }

    #[test]
    fn a_violation_without_a_bound_does_not_recede() {
        let mut bench = Bench::after_cut([10.0, 0.0], [f64::INFINITY, 0.0]);
        assert!(bench.may_cut(0, 30, 5.0, f64::INFINITY));
    }

    #[test]
    fn a_cut_by_one_constraint_can_make_the_violation_of_another_recede() {
        let mut bench = Bench::after_cut([2.0, 5.0], [2.0, 100.0]);
        assert!(!bench.may_cut(1, 30, 5.0, 70.0));
        // Each of them waits on its own from then on.
        assert!(bench.may_cut(0, 31, 2.0, 2.0));
        assert!(!bench.may_cut(1, 59, 5.0, 70.0));
        assert!(bench.may_cut(1, 60, 5.0, 70.0));
    }
}
