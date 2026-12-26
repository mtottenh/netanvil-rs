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
use super::reaction::Reaction;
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
    /// Cuts, commands and violations whose effect or end is awaited.
    reaction: Reaction,
    /// Average time from the first cut to the end of an episode, in seconds.
    recovery: Option<f64>,
    stalled_since: Option<Instant>,
    /// At least one request has completed.
    answered: bool,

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
            reaction: Reaction::new(config.constraints.len() + 1),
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
            recovery: None,
            stalled_since: None,
            answered: false,
            binding: None,
            backoff_count: 0,
            ticks: 0,
            clock: config.clock,
            trace: config.trace,
        }
    }

    /// Slot in `reaction` and `binding` that stands for a stalled target.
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

    /// Same for every slot, the last of which is for missing completions.
    fn delays(&self) -> Vec<Duration> {
        (0..=self.constraints.len())
            .map(|slot| self.delay_for(slot))
            .collect()
    }

    /// Whether the metrics may still show the rate before it was lowered by a
    /// command.
    fn awaits_command(&self, slot: usize, now: Instant) -> bool {
        self.reaction
            .awaits_command(slot, self.delay_for(slot), now)
    }

    /// Wait for the effect of a command that has lowered the rate, as after a
    /// cut. Otherwise the new rate gets a cut for what the old one has caused.
    fn wait_for_command(&mut self, now: Instant) {
        let since = self.history.last_above(self.rate * CLEARLY_HIGHER);
        let delays = self.delays();
        self.reaction.command(self.rate, since, &delays, now);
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
                let was_floored = self.reaction.last_cut_was_floored();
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
        let delay = self.delay_for(slot);
        let begins = self
            .reaction
            .cut(slot, floored, severities, momentary, delay, now);
        self.backoff_count += 1;
        if begins {
            self.growth
                .record_failure(self.reaction.culprit().unwrap_or(self.rate));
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
            self.reaction.requests_pile_up(now);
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

        let delays = self.delays();
        self.reaction.window(&momentary, &delays, now);

        let violated = stalled || evaluations.iter().flatten().any(|e| e.violated);
        let worst = (0..severities.len())
            .max_by(|a, b| severities[*a].total_cmp(&severities[*b]))
            .unwrap_or(stall_slot);
        let caused = self.delay_for(worst);
        self.reaction
            .violation(violated, || self.history.rate_before(now, caused));
        let healthy = !stalled
            && summary.total_requests > 0
            && evaluations.iter().any(Option::is_some)
            && evaluations.iter().flatten().all(|e| e.healthy);
        if summary.total_requests > 0 && !violated {
            if let Some(length) = self.reaction.violation_over(now) {
                let secs = length.as_secs_f64();
                self.recovery = Some(self.recovery.map_or(secs, |old| {
                    RECOVERY_ALPHA * secs + (1.0 - RECOVERY_ALPHA) * old
                }));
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
        // prove nothing, also if it was the client that did not get on.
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
        let answers = summary.total_requests as f64;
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
            let delay = this.delay_for(slot);
            let (severity, momentary) = (severities[slot], momentary[slot]);
            let verdict = this
                .reaction
                .consider_cut(slot, severity, momentary, delay, now);
            if verdict.cuts() {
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
            self.reaction.descend_to(target, slot);
        }
        if let Some(descent) = self.reaction.descent() {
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
        self.reaction.applied(rate, self.bounds.min_rps, now);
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
        self.reaction.resume();
        self.stalled_since = None;
        if let Some(held) = self.held.take() {
            // The rate may have been held for less than a window.
            self.history.record(now, held);
            self.wait_for_command(now);
        }
        self.history.start_over(now);
        self.cooldown_until = now;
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
