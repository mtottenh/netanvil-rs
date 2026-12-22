//! Known-good rate: evidence-based lower limit for a single backoff.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use netanvil_types::{FloorPolicyConfig, POLICY_TICK};

/// Windows that must be healthy in a row before a rate counts as proven.
const MIN_WINDOWS: usize = 3;
const MIN_SPAN: Duration = POLICY_TICK.saturating_mul(3);

pub struct KnownGoodRate {
    config: FloorPolicyConfig,
    /// End time and rate of the latest consecutive healthy windows.
    streak: VecDeque<(Instant, f64)>,
    rate: Option<f64>,
    proven_at: Instant,
}

impl KnownGoodRate {
    pub fn new(config: FloorPolicyConfig, now: Instant) -> Self {
        Self {
            config,
            streak: VecDeque::new(),
            rate: None,
            proven_at: now,
        }
    }

    /// Record one window. `delay` is how long the metrics take to show the
    /// effect of a rate; a shorter streak proves nothing about that rate.
    /// Returns the rate that the latest windows prove to be healthy, if any.
    pub fn observe(
        &mut self,
        now: Instant,
        rate: f64,
        healthy: bool,
        delay: Duration,
    ) -> Option<f64> {
        let periods = (now.duration_since(self.proven_at).as_secs_f64()
            / self.config.window.as_secs_f64())
        .floor();
        if let (Some(known), true) = (self.rate.as_mut(), periods >= 1.0) {
            *known *= 0.95f64.powf(periods);
            self.proven_at += self
                .config
                .window
                .mul_f64(periods)
                .min(now - self.proven_at);
        }

        if !healthy {
            self.streak.clear();
            return None;
        }
        self.streak.push_back((now, rate));
        let span = MIN_SPAN.max(delay);
        while self.streak.len() > MIN_WINDOWS && now.duration_since(self.streak[1].0) >= span {
            self.streak.pop_front();
        }
        if self.streak.len() < MIN_WINDOWS || now.duration_since(self.streak[0].0) < span {
            return None;
        }
        let proven = self.streak.iter().map(|s| s.1).fold(f64::MAX, f64::min);
        if self.rate.map_or(true, |known| proven >= known) {
            self.rate = Some(proven);
            self.proven_at = now;
        }
        Some(proven)
    }

    pub fn floor(&self) -> Option<f64> {
        self.rate
            .map(|rate| rate * self.config.fraction)
            .filter(|floor| *floor > 0.0)
    }

    /// A violation persisted at the floor: what was proven no longer holds.
    pub fn discard(&mut self) {
        self.rate = None;
        self.streak.clear();
    }

    /// The rate changed for reasons outside the controller.
    pub fn restart_streak(&mut self) {
        self.streak.clear();
    }
}
